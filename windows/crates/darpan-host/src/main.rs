//! `darpan-host.exe` CLI entry point (`#81 §3`, `#88`):
//! Flags: `--tray`, `--headless`, `--listen 127.0.0.1:<port>`, `--no-tailnet`,
//! `--password <pw>`, `--synthetic`, `--set-password`, `--self-test`, `--allow-missing-mf`,
//! `--doctor`, `--version`.

use std::io::{self, Write};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use darpan_host::auth::AuthStore;
use darpan_host::control::{spawn_tailnet_supervisor, start_control_server};
use darpan_host::doctor::run_doctor;
use darpan_host::fs_server::FsBackend;
use darpan_host::self_test::run_self_test;
use darpan_host::server::{bind_protocol_listener, serve_protocol};
use darpan_host::session::{HostConfig, HostHub};
use darpan_host::tray::run_tray_loop;
use darpan_host::{data_dir, HOST_VERSION};

#[derive(Debug)]
struct Args {
    tray: bool,
    headless: bool,
    listen: SocketAddr,
    no_tailnet: bool,
    password: Option<String>,
    synthetic: bool,
    set_password: bool,
    self_test: bool,
    allow_missing_mf: bool,
    doctor: bool,
    version: bool,
    data_dir: Option<PathBuf>,
}

fn parse_args() -> Result<Args, String> {
    let mut a = Args {
        tray: false,
        headless: false,
        listen: "127.0.0.1:47470".parse().unwrap(),
        no_tailnet: false,
        password: None,
        synthetic: false,
        set_password: false,
        self_test: false,
        allow_missing_mf: false,
        doctor: false,
        version: false,
        data_dir: None,
    };

    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--tray" => a.tray = true,
            "--headless" => a.headless = true,
            "--no-tailnet" => a.no_tailnet = true,
            "--synthetic" => a.synthetic = true,
            "--set-password" => a.set_password = true,
            "--self-test" => a.self_test = true,
            "--allow-missing-mf" => a.allow_missing_mf = true,
            "--doctor" => a.doctor = true,
            "--version" | "-V" => a.version = true,
            "--listen" => {
                let val = it.next().ok_or("--listen requires 127.0.0.1:<port>")?;
                let addr: SocketAddr = val
                    .parse()
                    .map_err(|_| format!("invalid --listen address: {val}"))?;
                if !addr.ip().is_loopback() {
                    return Err("--listen must bind to a loopback address (127.0.0.1 or ::1)".into());
                }
                a.listen = addr;
            }
            "--password" => {
                let val = it.next().ok_or("--password requires a value")?;
                a.password = Some(val);
            }
            "--data-dir" => {
                let val = it.next().ok_or("--data-dir requires a path")?;
                a.data_dir = Some(PathBuf::from(val));
            }
            "--help" | "-h" => {
                print_help();
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    if !a.tray && !a.headless {
        // Default to tray mode on Windows interactive runs, headless on non-Windows.
        a.tray = cfg!(windows);
        a.headless = !a.tray;
    }
    Ok(a)
}

fn print_help() {
    println!(
        "Darpan Host {HOST_VERSION}\n\
         Usage: darpan-host [OPTIONS]\n\
           --tray                  Run with native Windows system tray icon (default on Windows)\n\
           --headless              Run without system tray icon\n\
           --listen <addr:port>    Loopback protocol bind address (default 127.0.0.1:47470)\n\
           --no-tailnet            Do not attach/spawn darpan-net.exe\n\
           --password <pw>         Memory-only password (CI/testing; never written to disk)\n\
           --synthetic             Use synthetic capture & H.264 stream (CI/testing)\n\
           --set-password          Interactively set and persist the host access password\n\
           --self-test             Run built-in host verification checks and exit\n\
           --allow-missing-mf      Allow skipped MF H.264 codec check on Windows Server CI\n\
           --doctor                Print GPU, encoder, audio, tailnet and integrity diagnostics\n\
           --version               Print version and exit"
    );
}

#[cfg(windows)]
fn enable_dpi_awareness() {
    use windows::Win32::UI::HiDpi::{
        SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
    };
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

#[cfg(not(windows))]
fn enable_dpi_awareness() {}

fn run_set_password(dir: &PathBuf) -> Result<(), String> {
    let mut store = AuthStore::open(dir.join("host-auth.json"));
    print!("Enter new Darpan host password (min 8 chars, blank to generate random): ");
    let _ = io::stdout().flush();
    let mut line = String::new();
    io::stdin()
        .read_line(&mut line)
        .map_err(|e| format!("read stdin: {e}"))?;
    let trimmed = line.trim();
    if trimmed.is_empty() {
        let pw = store.generate()?;
        println!("Generated and saved host password: {pw}");
    } else {
        store.set_password(trimmed, true)?;
        println!("Saved host password.");
    }
    Ok(())
}

fn main() -> ExitCode {
    enable_dpi_awareness();
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::from(2);
        }
    };

    if args.version {
        println!("darpan-host {HOST_VERSION}");
        return ExitCode::SUCCESS;
    }
    if args.doctor {
        run_doctor();
        return ExitCode::SUCCESS;
    }
    if args.self_test {
        return match run_self_test(args.allow_missing_mf) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("self-test failed: {e}");
                ExitCode::FAILURE
            }
        };
    }

    let dir = args.data_dir.unwrap_or_else(data_dir);
    if args.set_password {
        return match run_set_password(&dir) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("error: {e}");
                ExitCode::FAILURE
            }
        };
    }

    let auth_store = if let Some(ref pw) = args.password {
        match AuthStore::memory_only(pw) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("invalid --password: {e}");
                return ExitCode::FAILURE;
            }
        }
    } else {
        let mut s = AuthStore::open(dir.join("host-auth.json"));
        if let Err(e) = s.ensure_configured() {
            eprintln!("failed to initialize host password: {e}");
            return ExitCode::FAILURE;
        }
        s
    };

    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(e) => {
            eprintln!("tokio runtime init failed: {e}");
            return ExitCode::FAILURE;
        }
    };

    let hub_cfg = HostConfig {
        synthetic: args.synthetic,
        synthetic_size: (640, 360),
        data_dir: dir.clone(),
        listening_port: args.listen.port(),
        fs_backend: FsBackend::host_default(),
    };
    let hub = HostHub::new(hub_cfg, auth_store);

    let startup = rt.block_on(async {
        let listener = bind_protocol_listener(args.listen).await?;
        let bound_addr = listener.local_addr()?;
        hub.set_listening_port(bound_addr.port());

        let ctl_file = if args.password.is_some() {
            None
        } else {
            Some(dir.join("host-ctl.json"))
        };
        let ctl_handle = start_control_server(Arc::clone(&hub), ctl_file).await?;
        if !args.no_tailnet {
            spawn_tailnet_supervisor(Arc::clone(&hub), bound_addr.port());
        }
        let hub_srv = Arc::clone(&hub);
        tokio::spawn(async move {
            serve_protocol(listener, hub_srv).await;
        });
        Ok::<_, io::Error>((bound_addr, ctl_handle))
    });

    let (bound_addr, _ctl_handle) = match startup {
        Ok(v) => v,
        Err(e) => {
            eprintln!("failed to start darpan-host: {e}");
            return ExitCode::FAILURE;
        }
    };

    if args.headless {
        // Print machine-friendly startup line for CI / headless scripts.
        println!(
            "{{\"listening\":\"http://{bound_addr}\",\"ctl\":\"http://{}\"}}",
            _ctl_handle.addr
        );
        let hub_sig = Arc::clone(&hub);
        rt.block_on(async move {
            let mut shut = hub_sig.subscribe_shutdown();
            tokio::select! {
                _ = shut.recv() => {}
                _ = tokio::signal::ctrl_c() => {
                    hub_sig.request_shutdown("SIGINT");
                }
            }
        });
    } else {
        run_tray_loop(Arc::clone(&hub));
    }

    ExitCode::SUCCESS
}
