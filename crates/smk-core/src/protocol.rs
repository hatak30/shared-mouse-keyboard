//! Wire protocol spoken between peers over the TLS connection.
//!
//! Frames are `u32` big-endian length + bincode-encoded [`Message`].

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use uuid::Uuid;

use crate::layout::Layout;

/// Bumped whenever the message format changes incompatibly.
pub const PROTOCOL_VERSION: u32 = 2;
/// Hard cap for a single frame (clipboard images can be large).
pub const MAX_FRAME: usize = 512 * 1024 * 1024;
/// Cap for machines that aren't paired: they only introduce themselves and pair.
pub const MAX_FRAME_UNPAIRED: usize = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Os {
    MacOs,
    Windows,
    Linux,
    Other,
}

impl Os {
    pub fn current() -> Self {
        if cfg!(target_os = "macos") {
            Os::MacOs
        } else if cfg!(target_os = "windows") {
            Os::Windows
        } else if cfg!(target_os = "linux") {
            Os::Linux
        } else {
            Os::Other
        }
    }
}

/// Rectangle in the platform's global desktop coordinate space
/// (points on macOS, physical pixels on Windows / X11).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl Rect {
    pub fn right(&self) -> f64 {
        self.x + self.w
    }
    pub fn bottom(&self) -> f64 {
        self.y + self.h
    }
    pub fn center(&self) -> (f64, f64) {
        (self.x + self.w / 2.0, self.y + self.h / 2.0)
    }
    /// False for a screen no cursor can be on (e.g. 0×0, reported while no
    /// display is active).
    pub fn is_usable(&self) -> bool {
        [self.x, self.y, self.w, self.h].iter().all(|v| v.is_finite()) && self.w >= 1.0 && self.h >= 1.0
    }
    /// Never panics, unlike `f64::clamp`, whatever the size of the rectangle.
    pub fn clamp(&self, x: f64, y: f64) -> (f64, f64) {
        (
            x.min(self.right() - 1.0).max(self.x),
            y.min(self.bottom() - 1.0).max(self.y),
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

/// Input event as sent over the wire. Keys use Linux evdev key codes as the
/// canonical, platform-neutral representation (see [`crate::keymap`]).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum InputEvent {
    /// Absolute position inside the receiver's screen rect.
    MouseMove { x: f64, y: f64 },
    MouseButton { button: MouseButton, down: bool },
    /// Scroll in 1/120 notch units (positive y = up, positive x = right).
    Scroll { dx: i32, dy: i32 },
    Key { code: u16, down: bool },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Hello {
    pub protocol: u32,
    pub node_id: Uuid,
    pub name: String,
    pub os: Os,
    pub app_version: String,
    /// TCP port this node listens on.
    pub port: u16,
    pub screen: Rect,
    pub layout: Layout,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ClipboardData {
    pub text: Option<String>,
    pub html: Option<String>,
    pub rtf: Option<String>,
    pub image_png: Option<Vec<u8>>,
}

impl ClipboardData {
    pub fn is_empty(&self) -> bool {
        self.text.is_none()
            && self.html.is_none()
            && self.rtf.is_none()
            && self.image_png.is_none()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Message {
    Hello(Hello),
    /// Initiator asks the receiver to display a pairing code.
    PairRequest,
    /// Up to 0.4.4: the code itself. No longer accepted (it could be worked
    /// out without seeing it); kept so the message numbering stays the same.
    PairCode(String),
    PairResult { ok: bool, reason: String },
    /// Sender takes control of the receiver; cursor appears at (x, y).
    Enter { x: f64, y: f64 },
    /// Sender stops controlling the receiver.
    Leave,
    Input(InputEvent),
    /// Receiver's screen geometry changed.
    Screen(Rect),
    Layout(Layout),
    Clipboard(ClipboardData),
    Ping,
    Pong,
    /// Files were copied on the sender; contents are fetched separately.
    ClipboardFiles(crate::transfer::FileOffer),
    /// First frame on a dedicated transfer connection.
    FetchFiles { id: Uuid },
    /// A chunk of file `index` of the offer (transfer connection only).
    FileData { index: u32, data: Vec<u8> },
    FilesDone,
    FilesError(String),
    // Since 0.4.5. Older versions close the connection on messages they don't
    // know: only send these to machines that are new enough.
    /// Initiator, once the user typed the code: first half of the key
    /// exchange (see [`crate::pairing`]).
    PairStart(Vec<u8>),
    /// Receiver's half of the key exchange.
    PairReply(Vec<u8>),
    /// Initiator proves it was given the right code. Also carries its layout.
    PairConfirm { proof: [u8; 32], layout: Layout },
    /// Receiver accepts, proves it knows the code too, and sends the combined
    /// layout.
    PairAccept { proof: [u8; 32], layout: Layout },
    /// The sender doesn't consider the receiver paired (any more).
    Unpaired,
}

pub async fn write_frame<W: AsyncWrite + Unpin>(w: &mut W, msg: &Message) -> anyhow::Result<()> {
    let bytes = bincode::serialize(msg)?;
    anyhow::ensure!(bytes.len() <= MAX_FRAME, "frame too large");
    w.write_u32(bytes.len() as u32).await?;
    w.write_all(&bytes).await?;
    w.flush().await?;
    Ok(())
}

pub async fn read_frame<R: AsyncRead + Unpin>(r: &mut R) -> anyhow::Result<Message> {
    read_frame_max(r, || MAX_FRAME).await
}

/// `max` is asked once the frame's size is known.
pub async fn read_frame_max<R: AsyncRead + Unpin>(r: &mut R, max: impl FnOnce() -> usize) -> anyhow::Result<Message> {
    let len = r.read_u32().await? as usize;
    anyhow::ensure!(len <= max(), "frame too large: {len}");
    // Grow the buffer as data actually arrives instead of trusting the
    // length prefix, so an unauthenticated peer cannot make us allocate
    // hundreds of MB by sending a 4-byte header.
    let mut buf = Vec::with_capacity(len.min(64 * 1024));
    let n = (&mut *r).take(len as u64).read_to_end(&mut buf).await?;
    anyhow::ensure!(n == len, "connection closed mid-frame");
    Ok(bincode::deserialize(&buf)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamp_survives_empty_screens() {
        let r = Rect { x: 5.0, y: 0.0, w: 0.0, h: 0.0 };
        assert!(!r.is_usable());
        assert_eq!(r.clamp(100.0, 100.0), (5.0, 0.0));
        let r = Rect { x: 0.0, y: 0.0, w: 100.0, h: 50.0 };
        assert!(r.is_usable());
        assert_eq!(r.clamp(100.0, -3.0), (99.0, 0.0));
    }

    #[tokio::test]
    async fn frame_roundtrip_and_truncated_header() {
        let (mut a, mut b) = tokio::io::duplex(1024);
        write_frame(&mut a, &Message::Ping).await.unwrap();
        assert!(matches!(read_frame(&mut b).await.unwrap(), Message::Ping));

        // A header promising 400 MB followed by EOF must fail cleanly.
        let (mut a, mut b) = tokio::io::duplex(1024);
        a.write_u32(400 * 1024 * 1024).await.unwrap();
        drop(a);
        assert!(read_frame(&mut b).await.is_err());
    }
}
