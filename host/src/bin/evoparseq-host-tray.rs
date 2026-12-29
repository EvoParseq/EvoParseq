#![cfg_attr(windows, windows_subsystem = "windows")]
#[cfg(windows)]
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args == ["--version"] {
        println!(
            "EvoParseq host tray {} channel=local-IPC",
            env!("CARGO_PKG_VERSION")
        );
        return;
    }
    let result = match &args[..] {
        [cmd, pid, nonce] if cmd == "export-logs" => {
            if evoparseq_host::send_logs(pid, nonce).is_err() {
                std::process::exit(1);
            }
            return;
        }
        [] => evoparseq_host::run_tray(None),
        [event] => evoparseq_host::run_tray(Some(event)),
        _ => Err(anyhow::anyhow!("Invalid tray arguments")),
    };
    if let Err(error) = result {
        unsafe {
            use windows_sys::Win32::UI::WindowsAndMessaging::*;
            let text: Vec<u16> = error.to_string().encode_utf16().chain(Some(0)).collect();
            let title: Vec<u16> = "EvoParseq Host".encode_utf16().chain(Some(0)).collect();
            MessageBoxW(
                std::ptr::null_mut(),
                text.as_ptr(),
                title.as_ptr(),
                MB_OK | MB_ICONERROR,
            );
        }
        std::process::exit(1);
    }
}
#[cfg(not(windows))]
fn main() {}
