//! Publishes a live test pattern as the fMP4 track `testsrc--mp4`: ffmpeg (on `PATH`) encodes it, a `moq` node
//! on UDP 8080 fragments and publishes what it reads from ffmpeg's pipe. Pair with `video_client`.
//! `cargo run -p moq-cli --example video_server`

use std::os::fd::AsRawFd;
use std::process::{Command, Stdio};

use clap::Parser;

fn main() {
    env_logger::builder().filter_level(log::LevelFilter::Info).parse_default_env().init();
    let mut ffmpeg = Command::new("ffmpeg")
        .args(["-nostdin", "-v", "error", "-re", "-f", "lavfi", "-i", "testsrc=rate=30:size=1280x720"])
        .args(["-vf", "drawtext=text='%{localtime}':fontcolor=red:fontsize=40"])
        // a keyframe every second, where a subscriber joins
        .args(["-c:v", "libx264", "-preset", "veryfast", "-tune", "zerolatency", "-g", "30"])
        .args(["-movflags", "empty_moov+default_base_moof", "-frag_duration", "1", "-f", "mp4", "-"])
        .stdout(Stdio::piped())
        .spawn()
        .expect("ffmpeg on PATH");
    let video = ffmpeg.stdout.take().unwrap();
    let input = format!("testsrc--mp4#file=/dev/fd/{}", video.as_raw_fd());
    // the same as: moq --listen 8080 --pub testsrc --pub testsrc--mp4#passive --in testsrc--mp4 < video
    moq_cli::node::run(moq_cli::Args::parse_from(["moq", "--listen", "8080", "--pub", "testsrc", "--pub", "testsrc--mp4#passive", "--in", &input]));
    let _ = ffmpeg.wait();
}
