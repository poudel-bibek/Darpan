//! Darpan for Windows — native Win32 / D3D11 / Media Foundation / Direct2D / WASAPI client.

#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

#[cfg(windows)]
mod audio_out;
#[cfg(windows)]
mod clipboard;
#[cfg(windows)]
mod credentials;
#[cfg(all(windows, debug_assertions))]
mod debug_hooks;
#[cfg(windows)]
mod discovery;
#[cfg(windows)]
mod host_ctl;
#[cfg(windows)]
mod input_win;
#[cfg(windows)]
mod net;
#[cfg(windows)]
mod overlays;
#[cfg(windows)]
mod self_test;
#[cfg(windows)]
mod settings;
#[cfg(windows)]
mod tailnet;
#[cfg(windows)]
mod updater;
#[cfg(windows)]
mod video;
#[cfg(windows)]
mod webview_ui;
#[cfg(windows)]
mod window;

#[cfg(not(windows))]
fn main() {
    eprintln!("darpan-win is a Windows-only binary.");
}

#[cfg(windows)]
fn main() {
    use std::io::Write;

    use windows::Win32::System::Console::{
        AttachConsole, GetStdHandle, ATTACH_PARENT_PROCESS, STD_OUTPUT_HANDLE,
    };
    use windows::Win32::System::Ole::{OleInitialize, OleUninitialize};
    use windows::Win32::UI::HiDpi::{
        SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
    };

    let args: Vec<String> = std::env::args().skip(1).collect();
    let is_cli = args
        .iter()
        .any(|a| matches!(a.as_str(), "--self-test" | "--doctor" | "--version" | "-V" | "--help" | "-h"));

    // In release `windows_subsystem = "windows"` builds, only attach to a parent console when
    // stdout is not already redirected (preserving pipes/files used by CI and scripts).
    if is_cli {
        unsafe {
            let has_stdout = GetStdHandle(STD_OUTPUT_HANDLE)
                .ok()
                .is_some_and(|h| !h.is_invalid() && !h.0.is_null());
            if !has_stdout {
                let _ = AttachConsole(ATTACH_PARENT_PROCESS);
            }
        }
    }

    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("Darpan {}", updater::current_version());
        let _ = std::io::stdout().flush();
        return;
    }
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!(
            "Darpan {} — remote desktop for your Linux computer\n\n\
             Usage:\n  Darpan.exe              Launch Darpan\n  Darpan.exe --self-test  Run offline video/audio/D2D self-tests\n  Darpan.exe --doctor     Print GPU, decoder, audio, WebView2, and tailnet status",
            updater::current_version()
        );
        let _ = std::io::stdout().flush();
        return;
    }

    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    // OleInitialize (STA + OLE) is required for RegisterDragDrop (IDropTarget) and WebView2.
    let ole_ok = unsafe { OleInitialize(None).is_ok() };

    let exit_code = {
        // Scope MediaFoundationGuard so MFShutdown() always runs BEFORE OleUninitialize()
        // on every code path (including --self-test, --doctor, debug E2E, and errors).
        let _mf = video::MediaFoundationGuard::startup();

        if args.iter().any(|a| a == "--self-test") {
            let allow_missing_mf = args.iter().any(|a| a == "--allow-missing-mf")
                || std::env::var("DARPAN_ALLOW_MISSING_MF").as_deref() == Ok("1");
            match self_test::run_self_test(allow_missing_mf) {
                Ok(()) => 0,
                Err(e) => {
                    eprintln!("Darpan --self-test FAILED: {e}");
                    1
                }
            }
        } else if args.iter().any(|a| a == "--doctor") {
            self_test::run_doctor();
            0
        } else {
            #[cfg(debug_assertions)]
            let debug_exit: Option<i32> = debug_hooks::maybe_run_debug_e2e().map(|res| match res {
                Ok(()) => 0,
                Err(e) => {
                    eprintln!("Darpan debug E2E FAILED: {e}");
                    1
                }
            });
            #[cfg(not(debug_assertions))]
            let debug_exit: Option<i32> = None;

            if let Some(code) = debug_exit {
                code
            } else {
                match window::run_gui_app() {
                    Ok(()) => 0,
                    Err(e) => {
                        eprintln!("Darpan exited with error: {e}");
                        1
                    }
                }
            }
        }
    };

    if ole_ok {
        unsafe { OleUninitialize() };
    }
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    if exit_code != 0 {
        std::process::exit(exit_code);
    }
}
