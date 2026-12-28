#![cfg_attr(windows, windows_subsystem = "windows")]
fn main() {
    #[cfg(all(windows, embedded_tailcat))]
    evoparseq_core::register_tailcat_image(include_bytes!(env!("EVOPARSEQ_TAILCAT_DLL")));
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--licenses")) {
        print!(
            "{}",
            concat!(
                include_str!("../../LICENSE"),
                "\n",
                include_str!("../../GPU-EXCEPTION.md"),
                "\n",
                include_str!("../../THIRD-PARTY.txt")
            )
        );
        return;
    }
    if std::env::args().nth(1).as_deref() == Some("--version") {
        println!(
            "EvoParseq {} / EvoParseq protocol",
            env!("CARGO_PKG_VERSION")
        );
        return;
    }
    #[cfg(windows)]
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--evohevc-probe")) {
        let target = std::env::args().nth(2).unwrap_or_else(|| "all".into());
        if evoparseq_client::hevc_compute::probe(&target, std::env::args_os().nth(3)).is_err() {
            std::process::exit(1);
        }
        return;
    }
    #[cfg(windows)]
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--evohevc-video")) {
        let target = std::env::args().nth(2).unwrap_or_default();
        let Some(path) = std::env::args_os().nth(3) else {
            std::process::exit(2)
        };
        if evoparseq_client::hevc_compute::video_probe(&target, path).is_err() {
            std::process::exit(1);
        }
        return;
    }
    #[cfg(windows)]
    if let Err(error) = evoparseq_client::gui::run() {
        evoparseq_client::gui::show_error(&error.to_string());
    }
    #[cfg(not(windows))]
    eprintln!("This desktop build currently requires Windows.");
}
