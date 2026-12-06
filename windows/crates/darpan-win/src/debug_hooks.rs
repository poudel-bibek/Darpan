//! Debug-only loopback E2E harness (`DARPAN_URL`, `DARPAN_PASSWORD`, `DARPAN_DEBUG_CMDS`).
//! Compiled ONLY under `#[cfg(debug_assertions)]` and strictly restricted to loopback hosts.

#![cfg(debug_assertions)]

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use darpan_core::audio::{JitterBuffer, OPUS_SAMPLE_RATE};
use darpan_core::client::{Action, SessionEngine, State};
use darpan_core::display::Fit;
use darpan_core::files::{Conflict, FilesAccess, RemoteFs, Transfers};
use darpan_core::protocol::{HostAddress, Msg};
use futures_util::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::Message;

use crate::audio_out::OpusFrameDecoder;
use crate::net::{connect_websocket, HttpClient, HttpRemoteFs};
use crate::video::{
    is_mf_class_not_registered, synthetic_bt709_nv12_frame, D3dContext, H264Decoder,
};

pub fn maybe_run_debug_e2e() -> Option<Result<(), String>> {
    let url = std::env::var("DARPAN_URL").ok()?;
    if url.trim().is_empty() {
        return None;
    }
    Some(run_loopback_e2e(&url))
}

fn run_loopback_e2e(raw_url: &str) -> Result<(), String> {
    let addr = HostAddress::parse(raw_url).map_err(|e| format!("DARPAN_URL invalid: {e}"))?;
    if !HostAddress::is_loopback(&addr.host) {
        return Err(format!(
            "debug E2E refuses non-loopback DARPAN_URL host '{}'",
            addr.host
        ));
    }
    let password = std::env::var("DARPAN_PASSWORD").unwrap_or_else(|_| "darpan-test".to_string());
    let cmds_raw = std::env::var("DARPAN_DEBUG_CMDS").unwrap_or_else(|_| {
        "wait_frames:3,monitor:HDMI-1,fit,clip:win-e2e-clip,key:KeyA,pause,resume,files_roundtrip,disconnect"
            .to_string()
    });
    let cmds: Vec<String> = cmds_raw
        .split([',', ';'])
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();

    let allow_missing_mf = std::env::var("DARPAN_ALLOW_MISSING_MF").as_deref() == Ok("1");
    let mut mf_missing = false;

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("tokio init: {e}"))?;

    rt.block_on(async move {
        let mut d3d = D3dContext::new(false)?;
        let mut decoder: Option<H264Decoder> = None;
        let mut engine = SessionEngine::new("Darpan-Win-E2E", vec!["monitors".to_string()]);
        let _ = engine.set_video_active(true, 0.0);
        let _ = engine.set_audio(true);

        let mut ws = connect_websocket(&addr.websocket_url, None).await?;
        let epoch = Instant::now();
        let now_ms = || epoch.elapsed().as_secs_f64() * 1000.0;

        let _ = engine.connect(Some(password), None);
        engine.on_socket_open(now_ms());

        let mut decoded_frames = 0u32;
        let mut acks_sent = 0u32;
        let mut audio_packets = 0u32;
        let mut last_monitor: Option<String> = None;
        let mut files_access: Option<FilesAccess> = None;
        let mut audio_task: Option<tokio::task::JoinHandle<u32>> = None;

        // Wait until authenticated + first stream announced.
        let deadline = Instant::now() + Duration::from_secs(20);
        while !engine.is_authenticated() {
            if Instant::now() > deadline {
                return Err("timed out waiting for auth ok from fake_host".to_string());
            }
            let Some(msg) = tokio::time::timeout(Duration::from_secs(5), ws.next())
                .await
                .map_err(|_| "ws read timeout during auth".to_string())?
            else {
                return Err("ws closed before auth".to_string());
            };
            match msg.map_err(|e| format!("ws error: {e}"))? {
                Message::Text(txt) => {
                    let acts = engine.on_text(txt.as_bytes(), now_ms());
                    for a in acts {
                        match a {
                            Action::SendText(t) => {
                                ws.send(Message::Text(t.into()))
                                    .await
                                    .map_err(|e| e.to_string())?;
                            }
                            Action::StateChanged(State::Failed(f)) => {
                                return Err(format!("auth failed: {f:?}"));
                            }
                            Action::AudioToken { token, .. } => {
                                let aurl = addr.audio_url.clone();
                                audio_task = Some(tokio::spawn(async move {
                                    run_audio_probe(aurl, token).await
                                }));
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
        println!("[e2e] authenticated against {}", addr.origin);

        // Execute each debug command sequentially while pumping video decode + credit acks.
        for cmd in cmds {
            if let Some(n_str) = cmd.strip_prefix("wait_frames:") {
                let target = n_str.parse::<u32>().unwrap_or(2);
                let start_count = decoded_frames;
                let step_deadline = Instant::now() + Duration::from_secs(15);
                while decoded_frames < start_count + target {
                    if Instant::now() > step_deadline {
                        return Err(format!(
                            "timed out waiting for {target} decoded frames (got {})",
                            decoded_frames - start_count
                        ));
                    }
                    pump_one(
                        &mut ws,
                        &mut engine,
                        &mut d3d,
                        &mut decoder,
                        allow_missing_mf,
                        &mut mf_missing,
                        &mut decoded_frames,
                        &mut acks_sent,
                        &mut last_monitor,
                        &mut files_access,
                        &mut audio_task,
                        &addr,
                        now_ms(),
                    )
                    .await?;
                }
                println!("[e2e] decoded {decoded_frames} frames ({acks_sent} acks)");
            } else if let Some(mon) = cmd.strip_prefix("monitor:") {
                let acts = engine.select_monitor(mon);
                send_actions(&mut ws, acts).await?;
                let step_deadline = Instant::now() + Duration::from_secs(5);
                while last_monitor.as_deref() != Some(mon) {
                    if Instant::now() > step_deadline {
                        return Err(format!("host never confirmed monitor={mon} (last={last_monitor:?})"));
                    }
                    pump_one(
                        &mut ws,
                        &mut engine,
                        &mut d3d,
                        &mut decoder,
                        allow_missing_mf,
                        &mut mf_missing,
                        &mut decoded_frames,
                        &mut acks_sent,
                        &mut last_monitor,
                        &mut files_access,
                        &mut audio_task,
                        &addr,
                        now_ms(),
                    )
                    .await?;
                }
                println!("[e2e] monitor switched to {mon}");
            } else if cmd == "fit" {
                let fit = Fit::new(640, 360, 100);
                ws.send(Message::Text(Msg::res_fit(fit).into()))
                    .await
                    .map_err(|e| e.to_string())?;
                println!("[e2e] sent res.fit 640x360@100%");
            } else if let Some(clip) = cmd.strip_prefix("clip:") {
                ws.send(Message::Text(Msg::clip(clip).into()))
                    .await
                    .map_err(|e| e.to_string())?;
                println!("[e2e] sent clipboard update");
            } else if let Some(code) = cmd.strip_prefix("key:") {
                ws.send(Message::Text(Msg::key(code, true, false).into()))
                    .await
                    .map_err(|e| e.to_string())?;
                ws.send(Message::Text(Msg::key(code, false, false).into()))
                    .await
                    .map_err(|e| e.to_string())?;
                println!("[e2e] sent key {code}");
            } else if cmd == "pause" {
                let acts = engine.set_video_active(false, now_ms());
                send_actions(&mut ws, acts).await?;
                println!("[e2e] paused video (stop)");
            } else if cmd == "resume" {
                let acts = engine.set_video_active(true, now_ms());
                send_actions(&mut ws, acts).await?;
                let before = decoded_frames;
                let step_deadline = Instant::now() + Duration::from_secs(10);
                while decoded_frames == before {
                    if Instant::now() > step_deadline {
                        return Err("video did not resume after start".to_string());
                    }
                    pump_one(
                        &mut ws,
                        &mut engine,
                        &mut d3d,
                        &mut decoder,
                        allow_missing_mf,
                        &mut mf_missing,
                        &mut decoded_frames,
                        &mut acks_sent,
                        &mut last_monitor,
                        &mut files_access,
                        &mut audio_task,
                        &addr,
                        now_ms(),
                    )
                    .await?;
                }
                println!("[e2e] resumed video cleanly");
            } else if cmd == "files_roundtrip" {
                ws.send(Message::Text(Msg::FS.into()))
                    .await
                    .map_err(|e| e.to_string())?;
                let step_deadline = Instant::now() + Duration::from_secs(5);
                while files_access.is_none() {
                    if Instant::now() > step_deadline {
                        return Err("timed out waiting for /fs token".to_string());
                    }
                    pump_one(
                        &mut ws,
                        &mut engine,
                        &mut d3d,
                        &mut decoder,
                        allow_missing_mf,
                        &mut mf_missing,
                        &mut decoded_frames,
                        &mut acks_sent,
                        &mut last_monitor,
                        &mut files_access,
                        &mut audio_task,
                        &addr,
                        now_ms(),
                    )
                    .await?;
                }
                let access = files_access.clone().unwrap();
                let origin = addr.origin.clone();
                let handle = tokio::runtime::Handle::current();
                tokio::task::spawn_blocking(move || run_files_roundtrip(origin, access, handle))
                    .await
                    .map_err(|e| format!("files roundtrip join: {e}"))??;
                println!("[e2e] /fs/* list + mkdir + upload + download roundtrip OK");
            } else if cmd == "disconnect" {
                let _ = ws.close(None).await;
                break;
            }
        }

        if let Some(task) = audio_task {
            if let Ok(Ok(n)) = tokio::time::timeout(Duration::from_secs(2), task).await {
                audio_packets = n;
            }
        }
        if decoded_frames == 0 || acks_sent == 0 {
            return Err(format!(
                "expected decoded frames and acks (decoded={decoded_frames}, acks={acks_sent})"
            ));
        }
        println!(
            "[e2e] ALL PASSED (decoded={decoded_frames}, acks={acks_sent}, audio_packets={audio_packets})"
        );
        Ok(())
    })
}

async fn send_actions(
    ws: &mut tokio_tungstenite::WebSocketStream<crate::net::TransportStream>,
    acts: Vec<Action>,
) -> Result<(), String> {
    for a in acts {
        if let Action::SendText(t) = a {
            ws.send(Message::Text(t.into()))
                .await
                .map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn pump_one(
    ws: &mut tokio_tungstenite::WebSocketStream<crate::net::TransportStream>,
    engine: &mut SessionEngine,
    d3d: &mut D3dContext,
    decoder: &mut Option<H264Decoder>,
    allow_missing_mf: bool,
    mf_missing: &mut bool,
    decoded_frames: &mut u32,
    acks_sent: &mut u32,
    last_monitor: &mut Option<String>,
    files_access: &mut Option<FilesAccess>,
    audio_task: &mut Option<tokio::task::JoinHandle<u32>>,
    addr: &HostAddress,
    now_ms: f64,
) -> Result<(), String> {
    let Some(msg) = tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .map_err(|_| "ws read timeout".to_string())?
    else {
        return Err("ws closed unexpectedly".to_string());
    };
    let acts = match msg.map_err(|e| format!("ws error: {e}"))? {
        Message::Text(txt) => engine.on_text(txt.as_bytes(), now_ms),
        Message::Binary(bin) => engine.on_video_frame(&bin, now_ms),
        Message::Ping(p) => {
            ws.send(Message::Pong(p)).await.map_err(|e| e.to_string())?;
            Vec::new()
        }
        _ => Vec::new(),
    };
    for a in acts {
        match a {
            Action::SendText(t) => {
                if t.contains(r#""t":"ack""#) {
                    *acks_sent += 1;
                }
                ws.send(Message::Text(t.into()))
                    .await
                    .map_err(|e| e.to_string())?;
            }
            Action::Stream(s) => match H264Decoder::new(Some(d3d), s.width, s.height) {
                Ok(d) => *decoder = Some(d),
                Err(e) if allow_missing_mf && is_mf_class_not_registered(&e) => {
                    *mf_missing = true;
                    *decoder = None;
                }
                Err(e) => return Err(e),
            },
            Action::ResetDecoder => {
                if let Some(d) = decoder.as_mut() {
                    d.flush();
                }
            }
            Action::DecodeVideo(job) => {
                let hw = if *mf_missing {
                    let f = synthetic_bt709_nv12_frame(64, 64, 180, 128, 128);
                    let _ = d3d.render_frame_to_bgra(&f)?;
                    *decoded_frames += 1;
                    false
                } else {
                    if decoder.is_none() {
                        match H264Decoder::new(Some(d3d), 640, 360) {
                            Ok(d) => *decoder = Some(d),
                            Err(e) if allow_missing_mf && is_mf_class_not_registered(&e) => {
                                *mf_missing = true;
                                let f = synthetic_bt709_nv12_frame(64, 64, 180, 128, 128);
                                let _ = d3d.render_frame_to_bgra(&f)?;
                                *decoded_frames += 1;
                            }
                            Err(e) => return Err(e),
                        };
                    }
                    if let Some(dec) = decoder.as_mut() {
                        let frames =
                            dec.decode_job(&job.avcc, job.sps.as_deref(), job.pps.as_deref())?;
                        if let Some(f) = frames.last() {
                            let _ = d3d.render_frame_to_bgra(f)?;
                            *decoded_frames += 1;
                        }
                        dec.hardware
                    } else {
                        false
                    }
                };
                let follow = engine.on_frame_decoded(
                    job.header,
                    job.submitted_ms,
                    now_ms + 1.0,
                    true,
                    hw,
                );
                for fa in follow {
                    if let Action::SendText(t) = fa {
                        if t.contains(r#""t":"ack""#) {
                            *acks_sent += 1;
                        }
                        ws.send(Message::Text(t.into()))
                            .await
                            .map_err(|e| e.to_string())?;
                    }
                }
            }
            Action::Modes(m) => {
                *last_monitor = m.monitor;
            }
            Action::Files(fa) => {
                *files_access = Some(fa);
            }
            Action::AudioToken { token, .. } if audio_task.is_none() => {
                let aurl = addr.audio_url.clone();
                *audio_task = Some(tokio::spawn(async move {
                    run_audio_probe(aurl, token).await
                }));
            }
            _ => {}
        }
    }
    Ok(())
}

async fn run_audio_probe(audio_url: String, token: String) -> u32 {
    let Ok(mut ws) = connect_websocket(&audio_url, None).await else {
        return 0;
    };
    let auth = serde_json::json!({ "t": "auth", "token": token }).to_string();
    if ws.send(Message::Text(auth.into())).await.is_err() {
        return 0;
    }
    let Ok(mut dec) = OpusFrameDecoder::new() else {
        return 0;
    };
    let jb = Arc::new(Mutex::new(JitterBuffer::new(OPUS_SAMPLE_RATE as f64)));
    let mut count = 0u32;
    let deadline = Instant::now() + Duration::from_secs(3);
    while count < 5 && Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(500), ws.next()).await {
            Ok(Some(Ok(Message::Binary(bin)))) => {
                if let Ok(mut b) = jb.lock() {
                    if dec.push_wire_packet(&bin, (count as f64) * 10.0, &mut b) {
                        count += 1;
                    }
                }
            }
            Ok(Some(Ok(_))) => {}
            _ => break,
        }
    }
    let _ = ws.close(None).await;
    count
}

fn run_files_roundtrip(
    origin: String,
    access: FilesAccess,
    rt: tokio::runtime::Handle,
) -> Result<(), String> {
    let mut rfs = HttpRemoteFs {
        origin,
        token: access.token,
        socks: None,
        client: HttpClient::new(),
        rt,
        cancel: None,
    };
    let listing = rfs.list(&access.home, false).map_err(|e| e.message())?;
    let remote_dir = format!("{}/e2e-{}", listing.path.trim_end_matches('/'), std::process::id());
    rfs.mkdir(&remote_dir).map_err(|e| e.message())?;

    let tmp = std::env::temp_dir().join(format!("darpan-e2e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).map_err(|e| e.to_string())?;
    let src = tmp.join("hello.txt");
    let payload = b"Darpan Windows loopback /fs/* roundtrip payload 12345";
    std::fs::write(&src, payload).map_err(|e| e.to_string())?;

    let mut send_q = Transfers::new();
    send_q.enqueue_send(&[src], &remote_dir);
    send_q.run_all(&mut rfs, |_, _| (Conflict::Replace, true));

    let remote_list = rfs.list(&remote_dir, false).map_err(|e| e.message())?;
    let uploaded = remote_list
        .entries
        .iter()
        .find(|e| e.name == "hello.txt")
        .cloned()
        .ok_or_else(|| "uploaded file not found in remote /fs/list".to_string())?;

    let dl_dir = tmp.join("dl");
    std::fs::create_dir_all(&dl_dir).map_err(|e| e.to_string())?;
    let mut recv_q = Transfers::new();
    recv_q.enqueue_receive(&[uploaded], &remote_dir, &dl_dir);
    recv_q.run_all(&mut rfs, |_, _| (Conflict::Replace, true));

    let got = std::fs::read(dl_dir.join("hello.txt")).map_err(|e| e.to_string())?;
    let _ = std::fs::remove_dir_all(&tmp);
    if got != payload {
        return Err("downloaded file bytes did not match uploaded payload".to_string());
    }
    Ok(())
}
