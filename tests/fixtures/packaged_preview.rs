use std::io::{BufRead, BufReader};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::thread;

use akibiyori::{BuildOptions, PreviewControl, PreviewEvent, ServeOptions, serve};

fn main() {
    let mut args = std::env::args_os().skip(1);
    let config = PathBuf::from(args.next().expect("config path"));
    let output = PathBuf::from(args.next().expect("preview output path"));
    let base_path = args
        .next()
        .expect("base path")
        .into_string()
        .expect("base path UTF-8");
    let control = PreviewControl::default();
    let reader_control = control.clone();
    thread::spawn(move || {
        let stdin = std::io::stdin();
        for line in BufReader::new(stdin.lock()).lines() {
            if matches!(line.as_deref(), Ok("cancel")) {
                reader_control.cancel();
                break;
            }
        }
    });

    let mut build = BuildOptions::new(config, output);
    build.base_path = base_path;
    if let Some(cobalt) = std::env::var_os("AKIBIYORI_COBALT") {
        build.cobalt = PathBuf::from(cobalt);
    }
    if let Some(pagefind) = std::env::var_os("AKIBIYORI_PAGEFIND") {
        build.pagefind = PathBuf::from(pagefind);
    }
    let options = ServeOptions::new(build).with_address(SocketAddr::new(
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        0,
    ));
    let result = serve(&options, &control, |event| match event {
        PreviewEvent::Ready { url, .. } => println!("READY {url}"),
        PreviewEvent::Rebuilt { .. } => println!("REBUILT"),
        PreviewEvent::BuildFailed { message } => eprintln!("BUILD_FAILED {message}"),
        _ => {}
    });
    if let Err(error) = result {
        eprintln!("PREVIEW_ERROR {error}");
        std::process::exit(1);
    }
}
