use anyhow::{bail, ensure, Result};

#[cfg(windows)]
#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    use evoparseq_host::{
        config::{Settings, Video},
        identity, session,
        windows::Capture,
    };
    use std::{io::Write, path::Path};
    let args: Vec<String> = std::env::args().skip(1).collect();
    let diagnostics = args.last().is_some_and(|arg| arg == "--diagnostics");
    let args = if diagnostics {
        evoparseq_host::diagnostics::enable_console()?;
        &args[..args.len() - 1]
    } else {
        &args[..]
    };
    match args {
        [version] if version=="--version"=>println!("EvoParseq experimental host {}",env!("CARGO_PKG_VERSION")),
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
        []=>println!("Experimental EvoParseq host\n  init <identity.dpapi>\n  capture <new-output.h264> <1..600 frames>\n  serve <host-settings.json>\n  receive <host-settings.json> <new-output.h264> (video-only recording)\n  --version\nAppend --diagnostics for controlled setup/MFT metadata on stderr.\nHost configuration contains identity and permitted peer only. Media and device settings are controlled by that authenticated client."),
        _=>bail!("invalid arguments; run without arguments for usage"),
    }
    Ok(())
}
#[cfg(not(windows))]
fn main() -> Result<()> {
    bail!("the experimental capture host currently requires Windows")
}
