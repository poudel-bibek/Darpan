//! `darpan-host.exe` CLI entry point (`#81 §3`, `#88`):
//! Flags: `--tray`, `--headless`, `--listen 127.0.0.1:<port>`, `--no-tailnet`,
//! `--password <pw>`, `--synthetic`, `--set-password`, `--self-test`, `--allow-missing-mf`,
//! `--doctor`, `--version`.

#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use std::io::{self, Write};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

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
    background: bool,
    headless: bool,
    service: bool,
    service_worker: bool,
    install_service: bool,
    uninstall_service: bool,
    migrate_from: Option<PathBuf>,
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
        background: false,
        headless: false,
        service: false,
        service_worker: false,
        install_service: false,
        uninstall_service: false,
        migrate_from: None,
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
            "--background" => a.background = true,
            "--headless" => a.headless = true,
            "--service" => a.service = true,
            "--service-worker" => {
                a.service_worker = true;
                a.tray = cfg!(windows);
                a.background = true;
            }
            "--install-service" => a.install_service = true,
            "--uninstall-service" => a.uninstall_service = true,
            "--migrate-from" => {
                let val = it.next().ok_or("--migrate-from requires a path")?;
                a.migrate_from = Some(PathBuf::from(val));
            }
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
                let _ = io::stdout().flush();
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
           --background            Start quietly in the system tray without opening the status window\n\
           --headless              Run without system tray icon\n\
           --install-service       Install & start DarpanHost Windows Service (Admin/UAC/lock screen)\n\
           --uninstall-service     Stop & remove DarpanHost Windows Service\n\
           --service               Internal entry point for Windows Service Control Manager\n\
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
fn attach_parent_console_if_needed() {
    use windows::Win32::System::Console::{
        AttachConsole, GetStdHandle, ATTACH_PARENT_PROCESS, STD_OUTPUT_HANDLE,
    };
    // In release `windows_subsystem = "windows"` builds, only attach to a parent console when
    // stdout is not already redirected (preserving pipes/files used by CI and scripts).
    unsafe {
        let has_stdout = GetStdHandle(STD_OUTPUT_HANDLE)
            .ok()
            .is_some_and(|h| !h.is_invalid() && !h.0.is_null());
        if !has_stdout {
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
}

#[cfg(not(windows))]
fn attach_parent_console_if_needed() {}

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
    let _ = io::stdout().flush();
    Ok(())
}

fn main() -> ExitCode {
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    let is_cli = raw_args.iter().any(|a| {
        matches!(
            a.as_str(),
            "--self-test"
                | "--doctor"
                | "--version"
                | "-V"
                | "--help"
                | "-h"
                | "--headless"
                | "--set-password"
                | "--install-service"
                | "--uninstall-service"
        )
    });
    if is_cli {
        attach_parent_console_if_needed();
    }

    enable_dpi_awareness();
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            attach_parent_console_if_needed();
            eprintln!("error: {e}");
            let _ = io::stderr().flush();
            return ExitCode::from(2);
        }
    };

    if args.version {
        println!("darpan-host {HOST_VERSION}");
        let _ = io::stdout().flush();
        return ExitCode::SUCCESS;
    }
    if args.doctor {
        run_doctor();
        let _ = io::stdout().flush();
        return ExitCode::SUCCESS;
    }
    if args.self_test {
        let code = match run_self_test(args.allow_missing_mf) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("self-test failed: {e}");
                ExitCode::FAILURE
            }
        };
        let _ = io::stdout().flush();
        let _ = io::stderr().flush();
        return code;
    }

    if args.install_service {
        let code = match darpan_host::service::install_service(args.migrate_from.as_deref()) {
            Ok(()) => {
                println!("Installed and started DarpanHost Windows Service.");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("install-service failed: {e}");
                ExitCode::FAILURE
            }
        };
        let _ = io::stdout().flush();
        let _ = io::stderr().flush();
        return code;
    }
    if args.uninstall_service {
        let code = match darpan_host::service::uninstall_service() {
            Ok(()) => {
                println!("Uninstalled DarpanHost Windows Service.");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("uninstall-service failed: {e}");
                ExitCode::FAILURE
            }
        };
        let _ = io::stdout().flush();
        let _ = io::stderr().flush();
        return code;
    }
    if args.service {
        return match darpan_host::service::run_service_dispatcher() {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("service dispatcher failed: {e}");
                ExitCode::FAILURE
            }
        };
    }

    // If Darpan Host is already running (tray or Windows Service), launching from the Start Menu
    // brings up the existing status window instead of silently failing on port 47470.
    // When the Windows Service was just started (e.g. right after install), wait briefly for its
    // console worker to register `DarpanHostTrayWindow` so user-mode never steals port 47470.
    if args.tray && !args.headless && !args.service_worker && !args.set_password {
        if darpan_host::tray::signal_existing_tray_instance(!args.background) {
            return ExitCode::SUCCESS;
        }
        if darpan_host::service::is_service_starting_or_running() {
            for _ in 0..50 {
                std::thread::sleep(Duration::from_millis(100));
                if darpan_host::tray::signal_existing_tray_instance(!args.background) {
                    return ExitCode::SUCCESS;
                }
                if !darpan_host::service::is_service_starting_or_running() {
                    break;
                }
            }
        }
    }

    let dir = args.data_dir.unwrap_or_else(|| {
        if args.service_worker || darpan_host::service::is_running_as_system() {
            darpan_host::service::service_data_dir()
        } else {
            data_dir()
        }
    });
    if args.set_password {
        let code = match run_set_password(&dir) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("error: {e}");
                ExitCode::FAILURE
            }
        };
        let _ = io::stdout().flush();
        let _ = io::stderr().flush();
        return code;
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
        let tailnet_handle = if !args.no_tailnet {
            Some(spawn_tailnet_supervisor(Arc::clone(&hub), bound_addr.port()))
        } else {
            None
        };
        let hub_srv = Arc::clone(&hub);
        let server_handle = tokio::spawn(async move {
            serve_protocol(listener, hub_srv).await;
        });
        Ok::<_, io::Error>((bound_addr, ctl_handle, tailnet_handle, server_handle))
    });

    let (bound_addr, _ctl_handle, tailnet_handle, server_handle) = match startup {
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
        let _ = io::stdout().flush();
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
        run_tray_loop(Arc::clone(&hub), !args.background);
        // Ensure shutdown is broadcast even if tray exited via WM_ENDSESSION/WM_QUIT directly.
        hub.request_shutdown("tray exiting");
    }

    // Wait cleanly for tailnet `/serve/stop` + child exit, protocol server loop exit,
    // and active session teardown (4004 close + input release + temp upload cleanup).
    rt.block_on(async {
        if let Some(th) = tailnet_handle {
            let _ = tokio::time::timeout(Duration::from_secs(3), th).await;
        }
        let _ = tokio::time::timeout(Duration::from_secs(1), server_handle).await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while hub.session_count() > 0 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    });

    ExitCode::SUCCESS
}
