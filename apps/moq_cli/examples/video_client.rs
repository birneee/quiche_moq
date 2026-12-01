//! Subscribes to the fMP4 track `testsrc--mp4` of `video_server` and writes it to stdout, e.g. for a player:
//! `cargo run -p moq-cli --example video_client | ffplay -`

use clap::Parser;

fn main() {
    env_logger::builder().filter_level(log::LevelFilter::Info).parse_default_env().init();
    // the same as: moq --connect https://127.0.0.1:8080 --sub testsrc--mp4#filter=next-group-start --out testsrc--mp4
    let args = ["moq", "--connect", "https://127.0.0.1:8080", "--sub", "testsrc--mp4#filter=next-group-start", "--out", "testsrc--mp4"];
    moq_cli::node::run(moq_cli::Args::parse_from(args));
}
