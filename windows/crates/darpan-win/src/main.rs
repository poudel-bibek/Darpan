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
    use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
    use windows::Win32::System::Console::{AttachConsole, ATTACH_PARENT_PROCESS};
    use windows::Win32::UI::HiDpi::{
        SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
    };

    let args: Vec<String> = std::env::args().skip(1).collect();
    let is_cli = args
        .iter()
        .any(|a| matches!(a.as_str(), "--self-test" | "--doctor" | "--version" | "-V" | "--help" | "-h"));

    // In release `windows_subsystem = "windows"` builds, attach to parent console for CLI output.
    if is_cli {
        unsafe {
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }

    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("Darpan {}", updater::current_version());
        return;
    }
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!(
            "Darpan {} — remote desktop for your Linux computer\n\n\
             Usage:\n  Darpan.exe              Launch Darpan\n  Darpan.exe --self-test  Run offline video/audio/D2D self-tests\n  Darpan.exe --doctor     Print GPU, decoder, audio, WebView2, and tailnet status",
            updater::current_version()
        );
        return;
    }

    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let com_ok = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok() };
    let _mf = video::MediaFoundationGuard::startup();

    let exit_code = if args.iter().any(|a| a == "--self-test") {
        match self_test::run_self_test() {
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
        if let Some(res) = debug_hooks::maybe_run_debug_e2e() {
            match res {
                Ok(()) => {
                    if com_ok {
                        unsafe { CoUninitialize() };
                    }
                    return;
                }
                Err(e) => {
                    eprintln!("Darpan debug E2E FAILED: {e}");
                    if com_ok {
                        unsafe { CoUninitialize() };
                    }
                    std::process::exit(1);
                }
            }
        }

        match window::run_gui_app() {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("Darpan exited with error: {e}");
                1
            }
        }
    };

    if com_ok {
        unsafe { CoUninitialize() };
    }
    if exit_code != 0 {
        std::process::exit(exit_code);
    }
}
