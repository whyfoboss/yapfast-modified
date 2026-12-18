// Local websocket + UDP streams shared by worker and Slint integration tests.
use std::{
    io::{BufRead, BufReader},
    path::Path,
    process::{Child, Command, Stdio},
};
use yapfast_core::yapfast_discord::{rtp::Codec, stream::StreamServer};
pub struct DualStreamServer {
    child: Child,
    port: u16,
}

impl DualStreamServer {
    pub fn with_tracks(tracks: Option<&Path>) -> Self {
        let script = {
            let dir = Path::new(env!("CARGO_MANIFEST_DIR"));
            let root = if dir.ends_with("yapfast-core") {
                dir.join("../..")
            } else {
                dir.to_owned()
            };
            root.join("testing/fake_dual_stream_server.ts")
        };
        let runtime = if std::env::var_os("YAPFAST_DUAL_NODE").is_some() {
            "node"
        } else {
            "bun"
        };
        let mut child = Command::new(runtime)
            .arg(&script)
            .args(tracks)
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("install Bun or select Node 24+ with YAPFAST_DUAL_NODE");
        let stdout = child.stdout.take().unwrap();
        let mut line = String::new();
        BufReader::new(stdout)
            .read_line(&mut line)
            .expect("server startup line");
        let url = line
            .trim()
            .strip_prefix("LISTENING ")
            .expect("LISTENING url");
        let port: u16 = url
            .rsplit(':')
            .next()
            .unwrap()
            .parse()
            .expect("server port");
        Self { child, port }
    }

    pub fn server_for(&self, streamer_id: &str, session: &str) -> StreamServer {
        let stream_key = format!("guild:100:200:{streamer_id}");
        StreamServer {
            token: format!("stream-token-{stream_key}"),
            stream_key,
            user_id: "1400000000000000001".into(),
            session_id: session.into(),
            rtc_server_id: "100".into(),
            endpoint: format!("ws://127.0.0.1:{}/voice", self.port),
        }
    }
}

impl Drop for DualStreamServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub fn moving_tracks() -> tempfile::TempDir {
    use yapfast_core::{
        encode::{Effort, Encoder},
        picture::I420,
    };
    let dir = tempfile::tempdir().unwrap();
    for (width, height) in [(1280u32, 720u32), (1920, 1080)] {
        let uv = vec![128u8; (width * height / 4) as usize];
        for (index, level) in [42, 198].into_iter().enumerate() {
            let mut enc =
                Encoder::new(Codec::H264, width, height, 25, 8000, Effort::Fastest, false).unwrap();
            let y = vec![level; (width * height) as usize];
            let pic = I420 {
                width,
                height,
                y: &y,
                u: &uv,
                v: &uv,
                strides: [width, width / 2, width / 2],
                color: Default::default(),
            };
            let packet = enc.encode_picture(&pic, 0, true).unwrap().unwrap();
            std::fs::write(
                dir.path().join(format!("{height}-{index}.h264")),
                packet.data,
            )
            .unwrap();
        }
    }
    dir
}
