//! Watches and writes the system clipboard on a background thread.
//!
//! Neither OS gives us a simple change notification without a window, but
//! both keep a counter that goes up on every change, which is cheap to poll.
//!
//! All clipboard access happens on one thread. On Windows, a second thread in
//! the same process can close the clipboard in the middle of a write.

use std::borrow::Cow;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::{PlatformError, Result};

const POLL: Duration = Duration::from_millis(250);
/// A change this soon after a write from another computer, with the same
/// content, is that write and not a new copy.
const OWN_WRITE_SEEN_WITHIN: Duration = Duration::from_secs(2);
/// The same content again this soon is the same copy announced twice.
const REPEAT_SEEN_WITHIN: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardContent {
    Text(String),
    /// Formatted text, with plain text for apps that can't use it.
    Html {
        html: String,
        text: String,
    },
    /// Uncompressed RGBA pixels.
    Image {
        width: u32,
        height: u32,
        rgba: Vec<u8>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardChange {
    Content(ClipboardContent),
    /// A password manager or similar marked this copy as secret. Its content
    /// was not read.
    Secret,
    /// Something was copied that isn't text or an image, such as files.
    Unreadable,
    /// A copy from another computer could not be put on the clipboard.
    WriteFailed(String),
}

enum Command {
    Write(ClipboardContent),
    /// Tests: write the way another app would, so it counts as a new copy.
    CopyAsOtherApp {
        content: ClipboardContent,
        secret: bool,
        done: mpsc::Sender<Result<()>>,
    },
    Summary(mpsc::Sender<String>),
    ReadText(mpsc::Sender<Option<String>>),
    Stop,
}

/// Runs until dropped.
pub struct Clipboard {
    commands: mpsc::Sender<Command>,
    thread: Option<JoinHandle<()>>,
}

impl Clipboard {
    /// Starts watching. `on_change` runs on the clipboard thread for every
    /// change made by something other than [`Clipboard::write`].
    pub fn start(on_change: impl FnMut(ClipboardChange) + Send + 'static) -> Result<Self> {
        let (commands, receiver) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("deskmesh-clipboard".into())
            .spawn(move || run(on_change, receiver, ready_tx))
            .map_err(|e| PlatformError::Os(format!("could not start the clipboard thread: {e}")))?;
        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                commands,
                thread: Some(thread),
            }),
            Ok(Err(e)) => Err(e),
            Err(_) => Err(PlatformError::Os(
                "the clipboard thread stopped unexpectedly".into(),
            )),
        }
    }

    /// Replaces the clipboard. This does not count as a change to report.
    pub fn write(&self, content: ClipboardContent) {
        let _ = self.commands.send(Command::Write(content));
    }

    /// Describes what is on the clipboard without revealing it: a text hash
    /// or an image size. Used by the self-tests. Waits for the clipboard
    /// thread, so don't call it from anything time-critical.
    pub fn summary(&self) -> String {
        let (reply, answer) = mpsc::channel();
        let _ = self.commands.send(Command::Summary(reply));
        answer.recv().unwrap_or_else(|_| "unavailable".to_string())
    }

    /// The clipboard's text, so a self-test can put it back afterwards.
    pub fn read_text(&self) -> Option<String> {
        let (reply, answer) = mpsc::channel();
        let _ = self.commands.send(Command::ReadText(reply));
        answer.recv().ok().flatten()
    }

    /// Writes the way another app would, so it counts as a new copy. Used by
    /// the self-tests.
    pub fn copy_as_other_app(&self, content: ClipboardContent, secret: bool) -> Result<()> {
        let (done, answer) = mpsc::channel();
        let _ = self.commands.send(Command::CopyAsOtherApp {
            content,
            secret,
            done,
        });
        answer
            .recv()
            .unwrap_or_else(|_| Err(PlatformError::Os("the clipboard thread stopped".into())))
    }
}

impl Drop for Clipboard {
    fn drop(&mut self) {
        let _ = self.commands.send(Command::Stop);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn run(
    mut on_change: impl FnMut(ClipboardChange),
    commands: mpsc::Receiver<Command>,
    ready: mpsc::Sender<Result<()>>,
) {
    let mut board = match arboard::Clipboard::new() {
        Ok(board) => {
            let _ = ready.send(Ok(()));
            board
        }
        Err(e) => {
            let _ = ready.send(Err(PlatformError::Os(format!(
                "could not open the clipboard: {e}"
            ))));
            return;
        }
    };
    let mut seen = imp::change_count();
    let mut own_write = None;
    let mut last_reported = None;
    let mut settling = false;
    loop {
        match commands.recv_timeout(POLL) {
            Ok(Command::Write(content)) => {
                if let Err(e) = write_with_retry(&mut board, &content) {
                    on_change(ClipboardChange::WriteFailed(e.to_string()));
                }
                // X11 reports changes as events, which can arrive after the
                // counter is read below.
                if cfg!(target_os = "linux") {
                    own_write = Some((content.summary(), Instant::now()));
                }
                // Our own write must not be reported back and sent out again.
                seen = imp::change_count();
                settling = false;
                continue;
            }
            Ok(Command::CopyAsOtherApp {
                content,
                secret,
                done,
            }) => {
                let result = if secret {
                    write_secret(&mut board, &content)
                } else {
                    write_content(&mut board, &content)
                };
                let _ =
                    done.send(result.map_err(|e| {
                        PlatformError::Os(format!("could not write the clipboard: {e}"))
                    }));
                continue;
            }
            Ok(Command::Summary(reply)) => {
                let _ = reply.send(summary_of(&mut board));
                continue;
            }
            Ok(Command::ReadText(reply)) => {
                let _ = reply.send(board.get_text().ok());
                continue;
            }
            Ok(Command::Stop) | Err(RecvTimeoutError::Disconnected) => return,
            Err(RecvTimeoutError::Timeout) => {}
        }
        let now = imp::change_count();
        if now != seen {
            seen = now;
            settling = true;
            continue;
        }
        // A password manager can mark a copy as secret just after making it, so
        // nothing is read until the clipboard has stopped changing.
        if !settling {
            continue;
        }
        settling = false;
        let change = if imp::is_secret() {
            ClipboardChange::Secret
        } else if let Ok(text) = board.get_text() {
            ClipboardChange::Content(match board.get().html() {
                Ok(html) if !html.is_empty() => ClipboardContent::Html { html, text },
                _ => ClipboardContent::Text(text),
            })
        } else if let Ok(image) = board.get_image() {
            ClipboardChange::Content(ClipboardContent::Image {
                width: image.width as u32,
                height: image.height as u32,
                rgba: image.bytes.into_owned(),
            })
        } else {
            ClipboardChange::Unreadable
        };
        if let (Some((written, at)), ClipboardChange::Content(content)) =
            (own_write.take(), &change)
            && *written == content.summary()
            && at.elapsed() < OWN_WRITE_SEEN_WITHIN
        {
            continue;
        }
        // Some Linux desktops announce one copy twice.
        if cfg!(target_os = "linux")
            && let ClipboardChange::Content(content) = &change
        {
            let repeat = last_reported.as_ref().is_some_and(
                |(earlier, at): &(ClipboardContent, Instant)| {
                    earlier == content && at.elapsed() < REPEAT_SEEN_WITHIN
                },
            );
            last_reported = Some((content.clone(), Instant::now()));
            if repeat {
                continue;
            }
        }
        on_change(change);
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use objc2_app_kit::NSPasteboard;
    use objc2_foundation::NSString;

    /// Types password managers set to say "don't record or sync this"
    /// (see nspasteboard.org).
    const SECRET_TYPES: [&str; 3] = [
        "org.nspasteboard.ConcealedType",
        "org.nspasteboard.TransientType",
        "org.nspasteboard.AutoGeneratedType",
    ];

    pub fn change_count() -> isize {
        NSPasteboard::generalPasteboard().changeCount()
    }

    pub fn is_secret() -> bool {
        let Some(types) = NSPasteboard::generalPasteboard().types() else {
            return false;
        };
        SECRET_TYPES
            .iter()
            .any(|secret| types.containsObject(&NSString::from_str(secret)))
    }
}

#[cfg(windows)]
mod imp {
    use windows::Win32::Foundation::{HANDLE, HGLOBAL};
    use windows::Win32::System::DataExchange::{
        CloseClipboard, GetClipboardData, GetClipboardSequenceNumber, IsClipboardFormatAvailable,
        OpenClipboard, RegisterClipboardFormatW,
    };
    use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
    use windows::core::{PCWSTR, w};

    pub fn change_count() -> u32 {
        // SAFETY: plain query.
        unsafe { GetClipboardSequenceNumber() }
    }

    fn format_of(name: PCWSTR) -> Option<u32> {
        // SAFETY: plain queries with a valid format name.
        unsafe {
            let format = RegisterClipboardFormatW(name);
            (format != 0 && IsClipboardFormatAvailable(format).is_ok()).then_some(format)
        }
    }

    /// Whether a yes-or-no clipboard format says no. If it can't be read, the
    /// answer is taken as no, so a secret is never sent by mistake.
    fn says_no(format: u32) -> bool {
        // SAFETY: the clipboard is opened and closed here on this one thread,
        // and the locked memory is only read for as long as it is locked, after
        // checking it is big enough.
        unsafe {
            if OpenClipboard(None).is_err() {
                return true;
            }
            let value = GetClipboardData(format).ok().and_then(|data: HANDLE| {
                let memory = HGLOBAL(data.0);
                if GlobalSize(memory) < size_of::<u32>() {
                    return None;
                }
                let locked = GlobalLock(memory).cast::<u32>();
                if locked.is_null() {
                    return None;
                }
                let value = locked.read_unaligned();
                let _ = GlobalUnlock(memory);
                Some(value)
            });
            let _ = CloseClipboard();
            value.is_none_or(|v| v == 0)
        }
    }

    /// Formats password managers add to keep a copy out of clipboard history
    /// and sync. Two of them are yes-or-no answers that many ordinary apps set
    /// to yes, so only a no counts.
    pub fn is_secret() -> bool {
        let always = [
            w!("ExcludeClipboardContentFromMonitorProcessing"),
            w!("Clipboard Viewer Ignore"),
        ];
        let if_no = [
            w!("CanIncludeInClipboardHistory"),
            w!("CanUploadToCloudClipboard"),
        ];
        always.into_iter().any(|name| format_of(name).is_some())
            || if_no.into_iter().filter_map(format_of).any(says_no)
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use std::cell::RefCell;
    use std::time::{Duration, Instant};

    use x11rb::COPY_DEPTH_FROM_PARENT;
    use x11rb::connection::Connection;
    use x11rb::protocol::Event;
    use x11rb::protocol::xfixes::{ConnectionExt as _, SelectionEventMask};
    use x11rb::protocol::xproto::{
        Atom, AtomEnum, ConnectionExt as _, CreateWindowAux, Window, WindowClass,
    };
    use x11rb::rust_connection::RustConnection;

    struct Watcher {
        conn: RustConnection,
        window: Window,
        clipboard: Atom,
        targets: Atom,
        reply_to: Atom,
        secret_hint: Atom,
        changes: u64,
    }

    thread_local! {
        /// Only the clipboard thread uses this. None without an X11 display.
        static WATCHER: RefCell<Option<Watcher>> = RefCell::new(Watcher::start());
    }

    impl Watcher {
        fn start() -> Option<Self> {
            let (conn, screen) = x11rb::connect(None).ok()?;
            let root = conn.setup().roots[screen].root;
            let atom = |name: &[u8]| Some(conn.intern_atom(false, name).ok()?.reply().ok()?.atom);
            let clipboard = atom(b"CLIPBOARD")?;
            let targets = atom(b"TARGETS")?;
            let reply_to = atom(b"DESKMESH_TARGETS")?;
            // The type password managers add to say "don't record or sync this".
            let secret_hint = atom(b"x-kde-passwordManagerHint")?;
            conn.xfixes_query_version(5, 0).ok()?.reply().ok()?;
            let window = conn.generate_id().ok()?;
            conn.create_window(
                COPY_DEPTH_FROM_PARENT,
                window,
                root,
                0,
                0,
                1,
                1,
                0,
                WindowClass::INPUT_ONLY,
                0,
                &CreateWindowAux::new(),
            )
            .ok()?;
            conn.xfixes_select_selection_input(
                window,
                clipboard,
                SelectionEventMask::SET_SELECTION_OWNER
                    | SelectionEventMask::SELECTION_WINDOW_DESTROY
                    | SelectionEventMask::SELECTION_CLIENT_CLOSE,
            )
            .ok()?;
            conn.flush().ok()?;
            Some(Self {
                conn,
                window,
                clipboard,
                targets,
                reply_to,
                secret_hint,
                changes: 0,
            })
        }

        /// Counts changes among waiting events. True if the answer to a
        /// request for the clipboard's types is among them.
        fn read_events(&mut self) -> bool {
            let mut answered = false;
            while let Ok(Some(event)) = self.conn.poll_for_event() {
                match event {
                    Event::XfixesSelectionNotify(_) => self.changes += 1,
                    Event::SelectionNotify(_) => answered = true,
                    _ => {}
                }
            }
            answered
        }

        fn has_secret_hint(&mut self) -> Option<bool> {
            self.conn
                .convert_selection(
                    self.window,
                    self.clipboard,
                    self.targets,
                    self.reply_to,
                    x11rb::CURRENT_TIME,
                )
                .ok()?;
            self.conn.flush().ok()?;
            let deadline = Instant::now() + Duration::from_millis(300);
            while !self.read_events() {
                if Instant::now() >= deadline {
                    return None;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            let reply = self
                .conn
                .get_property(true, self.window, self.reply_to, AtomEnum::ATOM, 0, 4096)
                .ok()?
                .reply()
                .ok()?;
            Some(reply.value32()?.any(|target| target == self.secret_hint))
        }
    }

    pub fn change_count() -> u64 {
        WATCHER.with_borrow_mut(|watcher| {
            watcher.as_mut().map_or(0, |watcher| {
                watcher.read_events();
                watcher.changes
            })
        })
    }

    /// If the owner of the clipboard doesn't answer, nothing is known about what
    /// it holds, and reading it would fail or wait too. Treated as ordinary.
    pub fn is_secret() -> bool {
        WATCHER.with_borrow_mut(|watcher| {
            watcher
                .as_mut()
                .and_then(Watcher::has_secret_hint)
                .unwrap_or(false)
        })
    }
}

#[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
mod imp {
    pub fn change_count() -> u64 {
        0
    }

    pub fn is_secret() -> bool {
        false
    }
}

fn summary_of(board: &mut arboard::Clipboard) -> String {
    if imp::is_secret() {
        return "secret".to_string();
    }
    if let Ok(text) = board.get_text() {
        ClipboardContent::Text(text).summary()
    } else if let Ok(image) = board.get_image() {
        format!("image:{}x{}", image.width, image.height)
    } else {
        "empty".to_string()
    }
}

fn write_content(
    board: &mut arboard::Clipboard,
    content: &ClipboardContent,
) -> std::result::Result<(), arboard::Error> {
    match content {
        ClipboardContent::Text(text) => board.set_text(text.as_str()),
        ClipboardContent::Html { html, text } => board.set_html(html.as_str(), Some(text.as_str())),
        ClipboardContent::Image {
            width,
            height,
            rgba,
        } => board.set_image(arboard::ImageData {
            width: *width as usize,
            height: *height as usize,
            bytes: Cow::Borrowed(rgba),
        }),
    }
}

/// Another app may hold the clipboard for a moment, so try a few times.
fn write_with_retry(
    board: &mut arboard::Clipboard,
    content: &ClipboardContent,
) -> std::result::Result<(), arboard::Error> {
    let mut result = write_content(board, content);
    for _ in 0..3 {
        if result.is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
        result = write_content(board, content);
    }
    result
}

fn write_secret(
    board: &mut arboard::Clipboard,
    content: &ClipboardContent,
) -> std::result::Result<(), arboard::Error> {
    let ClipboardContent::Text(text) = content else {
        return write_content(board, content);
    };
    let set = board.set();
    #[cfg(target_os = "macos")]
    let set = {
        use arboard::SetExtApple;
        set.exclude_from_history()
    };
    #[cfg(windows)]
    let set = {
        use arboard::SetExtWindows;
        set.exclude_from_monitoring()
    };
    #[cfg(target_os = "linux")]
    let set = {
        use arboard::SetExtLinux;
        set.exclude_from_history()
    };
    set.text(text.as_str())
}

impl ClipboardContent {
    /// What kind of item this is, for the log. Never contains the content.
    pub fn kind(&self) -> String {
        match self {
            Self::Text(text) => format!("text, {} bytes", text.len()),
            Self::Html { text, .. } => format!("formatted text, {} bytes", text.len()),
            Self::Image { width, height, .. } => format!("image, {width}x{height}"),
        }
    }

    /// A description that never contains the content itself.
    pub fn summary(&self) -> String {
        match self {
            // The plain text is what an app reading the clipboard gets back.
            Self::Text(text) | Self::Html { text, .. } => {
                let hash = text.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
                    (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
                });
                format!("text:{hash:016x}")
            }
            Self::Image { width, height, .. } => format!("image:{width}x{height}"),
        }
    }
}
