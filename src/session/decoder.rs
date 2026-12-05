// SPDX-License-Identifier: GPL-3.0-only

//! The H.264 decoder of the client cameras, in a sandboxed child process.
//!
//! The host relays the client's H.264 stream as it is: whoever controls the
//! client controls the bytes the decoder parses. The decoder does not run in
//! the session agent, which holds the user's clipboard, files and D-Bus
//! connections. It runs in `ameleo-display-agent camera-decoder`, one per
//! camera, started by the session agent:
//!
//! - it loads OpenH264 and creates its decoder, then locks itself down
//!   before it reads any byte of the stream ([`crate::sandbox`]): no file
//!   system and no network (Landlock), a short list of system calls
//!   (seccomp), no new privileges, and limits on memory, files and
//!   processes;
//! - it dies with the session agent (`PR_SET_PDEATHSIG`), and the agent
//!   kills it when the camera goes, when it breaks the protocol, or when it
//!   takes more than [`DECODE_TIMEOUT`] for one frame. The next frame
//!   starts another one, from the next key frame.
//!
//! The agent writes access units to the decoder's standard input and reads
//! back I420 pictures on file descriptor 3. It checks each picture's size
//! before reading it.

use std::io::{self, BufReader, BufWriter, Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc as std_mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use openh264::decoder::{Decoder as H264Decoder, DecoderConfig};
use openh264::formats::YUVSource;

/// Largest access unit sent to a decoder.
pub const MAX_ACCESS_UNIT: usize = 16 << 20;
/// Pictures a decoder may return for one access unit.
const MAX_PICTURES: usize = 2;
/// Time a decoder has for one access unit before it is killed.
pub const DECODE_TIMEOUT: Duration = Duration::from_secs(2);
/// Requests waiting for the decoder to read them.
const QUEUE: usize = 4;
/// The file descriptor the decoder writes its replies to.
const REPLY_FD: i32 = 3;

// Requests, agent to decoder: kind (u8), length (u32), data.
const REQ_DECODE: u8 = 0;
// Replies, decoder to agent.
/// Width (u32), height (u32), then the I420 picture, packed.
const REP_PICTURE: u8 = 0;
/// Status (u8): 0 decoded, 1 key frame needed (the decoder then exits).
/// Ends a decode request.
const REP_DONE: u8 = 1;
/// Length (u16), then a UTF-8 message: the decoder failed and exits.
const REP_FATAL: u8 = 2;

/// What one access unit gave.
#[derive(Debug, PartialEq, Eq)]
pub enum Decoded {
    Ok,
    /// The decoder lost track: it needs an IDR, and another process.
    NeedKeyFrame,
}

/// A picture: width, height, I420 packed.
pub type Picture = (u32, u32, Vec<u8>);

/// The size of a packed I420 picture.
pub fn i420_size(width: u32, height: u32) -> usize {
    let (w, h) = (width as usize, height as usize);
    w * h + 2 * w.div_ceil(2) * h.div_ceil(2)
}

/// A decoder process. Dropping it kills the process.
pub struct Decoder {
    requests: Option<std_mpsc::SyncSender<Vec<u8>>>,
    replies: std_mpsc::Receiver<Reply>,
    child: Child,
}

enum Reply {
    Picture(Picture),
    Done(Decoded),
}

impl Decoder {
    /// Starts `ameleo-display-agent camera-decoder`.
    pub fn new() -> Result<Self> {
        // The test binary is no agent: it runs the decoder through a test.
        #[cfg(test)]
        return Ok(tests::test_decoder());
        #[cfg_attr(test, allow(unreachable_code))]
        let mut cmd = Command::new(std::env::current_exe()?);
        cmd.arg("camera-decoder");
        Self::spawn(cmd)
    }

    fn spawn(mut cmd: Command) -> Result<Self> {
        let (reply_read, reply_write) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC)?;
        let write_fd = reply_write.as_raw_fd();
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit());
        // Between fork and exec: only async-signal-safe calls.
        unsafe {
            cmd.pre_exec(move || {
                // dup2 clears close-on-exec on the copy.
                if libc::dup2(write_fd, REPLY_FD) < 0 {
                    return Err(io::Error::last_os_error());
                }
                // Dies with the agent; and the agent may already be gone.
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) < 0 || libc::getppid() == 1 {
                    return Err(io::Error::other("the agent is gone"));
                }
                Ok(())
            });
        }
        let mut child = cmd.spawn().context("cannot start the camera decoder")?;
        drop(reply_write);
        let stdin = child.stdin.take().expect("piped");
        let (requests, queued) = std_mpsc::sync_channel::<Vec<u8>>(QUEUE);
        let (replied, replies) = std_mpsc::channel();
        std::thread::Builder::new()
            .name("decoder-in".into())
            .spawn(move || {
                let mut input = BufWriter::new(stdin);
                for req in queued {
                    if input.write_all(&req).and_then(|()| input.flush()).is_err() {
                        break;
                    }
                }
            })?;
        std::thread::Builder::new()
            .name("decoder-out".into())
            .spawn(move || {
                read_replies(BufReader::new(std::fs::File::from(reply_read)), &replied)
            })?;
        Ok(Self {
            requests: Some(requests),
            replies,
            child,
        })
    }

    /// Decodes one access unit; each picture goes to `emit`. An error means
    /// the decoder process is unusable: drop it.
    pub fn decode(&mut self, au: &[u8], mut emit: impl FnMut(Picture)) -> Result<Decoded> {
        if au.len() > MAX_ACCESS_UNIT {
            bail!("frame of {} bytes", au.len());
        }
        self.requests
            .as_ref()
            .expect("set until drop")
            .try_send(request(REQ_DECODE, au))
            .map_err(|_| anyhow!("the camera decoder stopped reading"))?;
        let deadline = Instant::now() + DECODE_TIMEOUT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.replies.recv_timeout(left) {
                Ok(Reply::Picture(p)) => emit(p),
                Ok(Reply::Done(status)) => return Ok(status),
                Err(std_mpsc::RecvTimeoutError::Timeout) => {
                    bail!("the camera decoder took more than {DECODE_TIMEOUT:?}")
                }
                Err(std_mpsc::RecvTimeoutError::Disconnected) => {
                    bail!("the camera decoder stopped")
                }
            }
        }
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        // Closing its input ends a decoder that behaves; the kill, one that
        // does not. Its threads end with its pipes.
        self.requests = None;
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn request(kind: u8, data: &[u8]) -> Vec<u8> {
    let mut req = Vec::with_capacity(5 + data.len());
    req.push(kind);
    req.extend_from_slice(&(data.len() as u32).to_le_bytes());
    req.extend_from_slice(data);
    req
}

/// Reads the decoder's replies until it exits or breaks the protocol.
/// Nothing in them is trusted: sizes are checked before anything is read.
fn read_replies(mut output: impl Read, replies: &std_mpsc::Sender<Reply>) {
    let mut pictures = 0;
    loop {
        let mut kind = [0u8];
        if output.read_exact(&mut kind).is_err() {
            return;
        }
        let reply = match kind[0] {
            REP_PICTURE => {
                let mut size = [0u8; 8];
                if output.read_exact(&mut size).is_err() {
                    return;
                }
                let width = u32::from_le_bytes(size[..4].try_into().expect("4 bytes"));
                let height = u32::from_le_bytes(size[4..].try_into().expect("4 bytes"));
                pictures += 1;
                if width == 0
                    || height == 0
                    || width > proto::camera::MAX_WIDTH
                    || height > proto::camera::MAX_HEIGHT
                    || pictures > MAX_PICTURES
                {
                    tracing::warn!(width, height, pictures, "camera decoder: bad picture");
                    return;
                }
                let mut data = vec![0; i420_size(width, height)];
                if output.read_exact(&mut data).is_err() {
                    return;
                }
                Reply::Picture((width, height, data))
            }
            REP_DONE => {
                let mut status = [0u8];
                if output.read_exact(&mut status).is_err() {
                    return;
                }
                pictures = 0;
                Reply::Done(if status[0] == 0 {
                    Decoded::Ok
                } else {
                    Decoded::NeedKeyFrame
                })
            }
            REP_FATAL => {
                let mut len = [0u8; 2];
                let mut msg = Vec::new();
                if output.read_exact(&mut len).is_ok() {
                    msg.resize(usize::from(u16::from_le_bytes(len)), 0);
                    let _ = output.read_exact(&mut msg);
                }
                tracing::warn!("camera decoder failed: {}", String::from_utf8_lossy(&msg));
                return;
            }
            other => {
                tracing::warn!("camera decoder: unknown reply {other}");
                return;
            }
        };
        if replies.send(reply).is_err() {
            return;
        }
    }
}

/// `camera-decoder`: the decoder process. Serves the agent until it closes
/// the input.
pub fn run_child() -> Result<()> {
    // SAFETY: the agent gave this process the descriptor; nothing else
    // owns it.
    let output: OwnedFd = unsafe { std::os::fd::FromRawFd::from_raw_fd(REPLY_FD) };
    let mut output = BufWriter::new(std::fs::File::from(output));
    let res = setup().and_then(|decoder| serve(decoder, io::stdin().lock(), &mut output));
    if let Err(e) = &res {
        let msg = format!("{e:#}");
        let msg = &msg.as_bytes()[..msg.len().min(1024)];
        let mut fatal = vec![REP_FATAL];
        fatal.extend_from_slice(&(msg.len() as u16).to_le_bytes());
        fatal.extend_from_slice(msg);
        let _ = output.write_all(&fatal).and_then(|()| output.flush());
    }
    res
}

/// The decoder, then the lock down: nothing of the stream is read before.
fn setup() -> Result<H264Decoder> {
    let api = super::camera::load_openh264().map_err(|e| anyhow!("OpenH264: {e}"))?;
    let decoder = H264Decoder::with_api_config(api, DecoderConfig::new())
        .map_err(|e| anyhow!("cannot create the H.264 decoder: {e}"))?;
    crate::sandbox::lock_down().context("cannot lock the decoder down")?;
    Ok(decoder)
}

fn serve(mut decoder: H264Decoder, mut input: impl Read, output: &mut impl Write) -> Result<()> {
    let mut header = [0u8; 5];
    let mut data = Vec::new();
    loop {
        match input.read_exact(&mut header) {
            Ok(()) => {}
            // The agent closed the pipe: done.
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(e) => return Err(e.into()),
        }
        let len = u32::from_le_bytes(header[1..].try_into().expect("4 bytes")) as usize;
        if len > MAX_ACCESS_UNIT {
            bail!("request of {len} bytes");
        }
        data.resize(len, 0);
        input.read_exact(&mut data)?;
        if header[0] != REQ_DECODE {
            bail!("unknown request {}", header[0]);
        }
        match decoder.decode(&data) {
            Ok(Some(yuv)) => {
                let (w, h) = yuv.dimensions();
                output.write_all(&[REP_PICTURE])?;
                output.write_all(&(w as u32).to_le_bytes())?;
                output.write_all(&(h as u32).to_le_bytes())?;
                write_i420(&yuv, output)?;
            }
            Ok(None) => {}
            // Lost track: this process ends, and the agent starts another
            // one, which waits for the next IDR. A new decoder would need
            // the library files, out of reach now.
            Err(_) => {
                output.write_all(&[REP_DONE, 1])?;
                output.flush()?;
                return Ok(());
            }
        }
        output.write_all(&[REP_DONE, 0])?;
        output.flush()?;
    }
}

/// The picture as packed I420: Y, then U, then V, without row padding.
fn write_i420(yuv: &impl YUVSource, output: &mut impl Write) -> io::Result<()> {
    let (w, h) = yuv.dimensions();
    let (sy, su, sv) = yuv.strides();
    let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
    for (plane, stride, pw, ph) in [
        (yuv.y(), sy, w, h),
        (yuv.u(), su, cw, ch),
        (yuv.v(), sv, cw, ch),
    ] {
        for row in 0..ph {
            let start = row * stride;
            output.write_all(&plane[start..start + pw])?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use openh264::formats::YUVSlices;

    struct Fake {
        dims: (usize, usize),
        y: Vec<u8>,
        u: Vec<u8>,
        v: Vec<u8>,
        strides: (usize, usize, usize),
    }

    impl YUVSource for Fake {
        fn dimensions(&self) -> (usize, usize) {
            self.dims
        }
        fn strides(&self) -> (usize, usize, usize) {
            self.strides
        }
        fn y(&self) -> &[u8] {
            &self.y
        }
        fn u(&self) -> &[u8] {
            &self.u
        }
        fn v(&self) -> &[u8] {
            &self.v
        }
    }

    #[test]
    fn i420_without_padding() {
        // 4x2 picture, rows padded to 8 (luma) and 4 (chroma).
        let f = Fake {
            dims: (4, 2),
            y: vec![1, 2, 3, 4, 0, 0, 0, 0, 5, 6, 7, 8, 0, 0, 0, 0],
            u: vec![9, 10, 0, 0],
            v: vec![11, 12, 0, 0],
            strides: (8, 4, 4),
        };
        let mut out = Vec::new();
        write_i420(&f, &mut out).unwrap();
        assert_eq!(out, [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]);
        assert_eq!(out.len(), i420_size(4, 2));
    }

    const CHILD_VAR: &str = "AMELEO_DISPLAY_AGENT_TEST_DECODER";

    /// The decoder process of the tests below: this test binary, running
    /// this test alone, with [`CHILD_VAR`] set.
    #[test]
    fn child() {
        if std::env::var_os(CHILD_VAR).is_none() {
            return;
        }
        let code = i32::from(run_child().is_err());
        std::process::exit(code);
    }

    pub(super) fn test_decoder() -> Decoder {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args([
            "--exact",
            "session::decoder::tests::child",
            "--test-threads=1",
        ])
        .env(CHILD_VAR, "1");
        Decoder::spawn(cmd).unwrap()
    }

    /// A gray picture with a lighter square, `n` frames, as H.264.
    fn stream(width: usize, height: usize, n: usize) -> Vec<Vec<u8>> {
        use openh264::encoder::{Encoder, EncoderConfig};
        let api = super::super::camera::load_openh264().expect("libopenh264");
        let mut encoder = Encoder::with_api_config(api, EncoderConfig::new()).unwrap();
        let (cw, ch) = (width / 2, height / 2);
        (0..n)
            .map(|i| {
                let mut y = vec![128u8; width * height];
                for row in 0..height / 4 {
                    let start = row * width + i * 2;
                    y[start..start + width / 4].fill(200);
                }
                let (u, v) = (vec![128u8; cw * ch], vec![128u8; cw * ch]);
                let src = YUVSlices::new((&y, &u, &v), (width, height), (width, cw, cw));
                encoder.encode(&src).unwrap().to_vec()
            })
            .collect()
    }

    /// Needs libopenh264.
    #[test]
    #[ignore]
    fn decodes_in_the_sandbox() {
        let frames = stream(64, 48, 5);
        let mut decoder = test_decoder();
        let mut pictures = Vec::new();
        for f in &frames {
            let status = decoder.decode(f, |p| pictures.push(p)).unwrap();
            assert_eq!(status, Decoded::Ok);
        }
        assert_eq!(pictures.len(), frames.len());
        for (w, h, data) in &pictures {
            assert_eq!((*w, *h), (64, 48));
            assert_eq!(data.len(), i420_size(64, 48));
        }
        // The first luma row: the lighter square, then gray.
        let (_, _, first) = &pictures[0];
        assert!(first[0] > 180 && first[40] < 150, "{:?}", &first[..64]);
    }

    /// Needs libopenh264.
    #[test]
    #[ignore]
    fn garbage_then_a_new_process() {
        let mut decoder = test_decoder();
        // Not a key frame: the decoder needs one, and its process ends.
        let frames = stream(64, 48, 3);
        let status = decoder.decode(&frames[2], |_| {}).unwrap();
        assert_eq!(status, Decoded::NeedKeyFrame);
        let mut garbage = vec![0, 0, 0, 1, 0x65];
        garbage.extend(std::iter::repeat_n(0xA5u8, 4096));
        drop(decoder);
        let mut decoder = test_decoder();
        let _ = decoder.decode(&garbage, |_| {});
        let mut decoder = test_decoder();
        let mut n = 0;
        assert_eq!(decoder.decode(&frames[0], |_| n += 1).unwrap(), Decoded::Ok);
        assert_eq!(n, 1);
    }

    #[test]
    fn a_decoder_that_hangs_is_dropped() {
        let mut cmd = Command::new("sleep");
        cmd.arg("30");
        let mut decoder = Decoder::spawn(cmd).unwrap();
        let t = Instant::now();
        let err = decoder.decode(&[0, 0, 0, 1], |_| {}).unwrap_err();
        assert!(err.to_string().contains("took more than"), "{err}");
        assert!(t.elapsed() < DECODE_TIMEOUT + Duration::from_secs(1));
    }

    #[test]
    fn a_picture_too_large_is_refused() {
        // A picture header of 100000 x 100000, written on the reply pipe.
        let mut cmd = Command::new("sh");
        cmd.args([
            "-c",
            r"printf '\000\240\206\001\000\240\206\001\000' >&3; sleep 30",
        ]);
        let mut decoder = Decoder::spawn(cmd).unwrap();
        let err = decoder.decode(&[0, 0, 0, 1], |_| {}).unwrap_err();
        assert!(err.to_string().contains("stopped"), "{err}");
    }

    #[test]
    fn a_locked_process_cannot_open_files() {
        use std::os::unix::process::ExitStatusExt;
        if std::env::var_os(CHILD_VAR).is_some() {
            return;
        }
        // In a child process: the lock down is for good.
        let out = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "session::decoder::tests::locked_child",
                "--test-threads=1",
                "--nocapture",
            ])
            .env(CHILD_VAR, "1")
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("locked down"), "{stderr}");
        // seccomp kills it on the open.
        assert_eq!(out.status.signal(), Some(libc::SIGSYS), "{stderr}");
    }

    #[test]
    fn locked_child() {
        if std::env::var_os(CHILD_VAR).is_none() {
            return;
        }
        crate::sandbox::lock_down().unwrap();
        // Memory still works.
        let mut buf = vec![0u8; 1 << 20];
        buf[12345] = 1;
        assert_eq!(buf.iter().map(|b| u32::from(*b)).sum::<u32>(), 1);
        eprintln!("locked down");
        let _ = std::fs::File::open("/etc/passwd");
        eprintln!("opened a file");
    }
}
