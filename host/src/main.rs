use anyhow::{bail, ensure, Result};

#[cfg(windows)]
fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match &args[..] {
        [command] if command == "--tailcat-udp-worker" => {
            return evoparseq_core::run_tailcat_worker()
        }
        #[cfg(feature = "nvenc")]
        [command, mode, input, output] if command == "evohevc-motion" => {
            return evoparseq_core::evohevc_sample::motion_probe(mode, input, output);
        }
        #[cfg(feature = "nvenc")]
        [command, output] if command == "evohevc-stream" || command == "evohevc-live-sample" => {
            let live = command == "evohevc-live-sample";
            if output == "-" {
                return evoparseq_core::evohevc_sample::write_profile(
                    &mut std::io::stdout().lock(),
                    live,
                );
            }
            let mut file = std::fs::File::create_new(output)?;
            return evoparseq_core::evohevc_sample::write_profile(&mut file, live);
        }
        [command, action] if command == "installer" => {
            return evoparseq_host::installer_action(action, None)
        }
        [command, action, owner] if command == "installer" => {
            return evoparseq_host::installer_action(action, Some(owner))
        }
        [command, mode] if command == "diagnostics" && matches!(mode.as_str(), "on" | "off") => {
            evoparseq_host::configure_diagnostics(mode == "on")?;
            println!("Service diagnostics {}. Applies within the service observation interval. File: %ProgramData%\\EvoParseqHost\\host-connection.jsonl", mode);
            return Ok(());
        }
        [command] if command == "service" => return evoparseq_host::run_service(),
        [command, owner] if command == "install-gui" => {
            let result = evoparseq_host::install_service(Some(owner), true);
            let message = match &result {
                Ok(()) => "Host service installed. Open the tray pairing window to copy the new host key and enter the permitted client key.".to_owned(),
                Err(error) => format!("Host service installation failed: {error:#}"),
            };
            let title: Vec<u16> = "EvoParseq Host\0".encode_utf16().collect();
            let message: Vec<u16> = message.encode_utf16().chain(Some(0)).collect();
            unsafe {
                use windows_sys::Win32::UI::WindowsAndMessaging::*;
                MessageBoxW(
                    std::ptr::null_mut(),
                    message.as_ptr(),
                    title.as_ptr(),
                    MB_OK
                        | if result.is_ok() {
                            MB_ICONINFORMATION
                        } else {
                            MB_ICONERROR
                        },
                );
            }
            return result;
        }
        [command] if command == "install" => return evoparseq_host::install_service(None, true),
        [command, owner] if command == "install" => {
            return evoparseq_host::install_service(Some(owner), true)
        }
        [command] if command == "install-manual" => {
            return evoparseq_host::install_service(None, false)
        }
        [command] if command == "uninstall" => return evoparseq_host::uninstall_service(),
        [command, event] if command == "worker" => return evoparseq_host::run_worker(event),
        _ => {}
    }
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(console(args))
}
#[cfg(windows)]
async fn console(args: Vec<String>) -> Result<()> {
    use evoparseq_core::{
        config::{Settings, Video},
        identity, session,
        windows::Capture,
    };
    use std::{io::Write, path::Path};
    let diagnostics = args.last().is_some_and(|arg| arg == "--diagnostics");
    let args = if diagnostics {
        evoparseq_core::diagnostics::enable_console()?;
        &args[..args.len() - 1]
    } else {
        &args[..]
    };
    match args {
        [version] if version=="--version"=>println!("EvoParseq Host {}",env!("CARGO_PKG_VERSION")),
        [command,path] if command=="init"=>println!("Pair this public key out of band: {}",{identity::create(Path::new(path))?;identity::public_pairing_key(Path::new(path))?}),
        [command,output,frames] if command=="capture"=>{
            let frames:u32=frames.parse()?;ensure!((1..=600).contains(&frames),"capture diagnostic supports 1..600 frames");
            let mut file=std::fs::OpenOptions::new().write(true).create_new(true).open(output)?;
            let mut capture=Capture::open(Video::default())?;
            for _ in 0..frames {file.write_all(&capture.next_access_unit()?)?;}
            println!("Captured {} submitted frames using the selected hardware H.264 backend; GPU BGRA-to-NV12 processing",capture.submitted_frames());
        }
        [command,config] if command=="serve"=>session::serve(&Settings::read_host(Path::new(config))?).await?,
        [command,config,output] if command=="receive"=>session::receive(&Settings::read(Path::new(config))?,Path::new(output)).await?,
        []=>println!("Experimental EvoParseq host\n  diagnostics on|off (administrator; applies live)\n  install [controller-user-SID] (administrator; automatic before sign-in)\n  install-manual (administrator; manual service start)\n  uninstall (administrator; retains pairing data)\n  evoparseq-host-tray.exe (ordinary-user tray controls)\n  init <identity.dpapi>\n  capture <new-output.h264> <1..600 frames>\n  serve <host-settings.json>\n  receive <host-settings.json> <new-output.h264> (video-only recording)\n  --version\nAppend --diagnostics for controlled setup/MFT metadata on stderr.\nHost configuration contains identity and permitted peer only. Media and device settings are controlled by that authenticated client."),
        _=>bail!("invalid arguments; run without arguments for usage"),
    }
    Ok(())
}
#[cfg(not(windows))]
fn main() -> Result<()> {
    bail!("the experimental capture host currently requires Windows")
}
