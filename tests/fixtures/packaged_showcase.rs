use std::path::PathBuf;

use akibiyori::{ShowcaseBuildOptions, build_showcase};

fn main() {
    let mut args = std::env::args_os().skip(1);
    let manifest = PathBuf::from(args.next().expect("showcase manifest path"));
    let output = PathBuf::from(args.next().expect("showcase output path"));
    let report = build_showcase(&ShowcaseBuildOptions::new(manifest, output))
        .expect("build every owner in the external showcase manifest");
    assert_eq!(
        report
            .sites
            .iter()
            .map(|site| site.id.as_str())
            .collect::<Vec<_>>(),
        ["demo", "docs"]
    );
    assert_eq!(report.entry_route, "/manual/docs/");
    println!("{}", report.served_dir.display());
}
