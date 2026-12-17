//! A terminal's screen, kept up to date on its own thread.
//!
//! The screen engine is not thread-safe, so each terminal's engine lives on a
//! dedicated thread and is reached through messages. The thread also passes
//! output to attached clients, in order, right after the snapshot they start
//! from, so a client never misses or repeats a byte.
//!
//! The screen answers every query the program asks its terminal; clients get
//! the output without the queries (see [`crate::vtfilter`]). It also keeps
//! what the programs report about themselves (see [`crate::status`]).

use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow};
use ghostty_vt::fmt::{Format, Formatter, FormatterOptions};
use ghostty_vt::selection::Selection;
use ghostty_vt::terminal::{Point, PointCoordinate};
use ghostty_vt::{Event, Terminal, TerminalOptions};
use tokio::sync::{mpsc, oneshot};

use crate::protocol::{Cursor, ProgramStatus, ReadFormat, ReadResult};
use crate::status::StatusBook;
use crate::vtfilter::{QueryFilter, Signal};

/// History kept per terminal, in bytes of screen memory.
const MAX_SCROLLBACK: usize = 4 << 20;
/// Cell size reported to programs that ask for pixel sizes.
const CELL_WIDTH_PX: u32 = 8;
const CELL_HEIGHT_PX: u32 = 16;
/// The answer to `OSC 7501 ; ?`: status reports are supported, with every
/// state and kind of the first revision.
const STATUS_SUPPORTED: &[u8] = b"\x1b]7501;?\x1b\\";

/// What an attached client receives.
#[derive(Debug)]
pub enum AttachMsg {
    Data(Vec<u8>),
    Exit(Option<i32>),
}

enum Cmd {
    Feed(Vec<u8>),
    Resize(u16, u16),
    Read {
        lines: Option<usize>,
        format: ReadFormat,
        reply: oneshot::Sender<Result<ReadResult, String>>,
    },
    Attach {
        tx: mpsc::Sender<AttachMsg>,
        history: usize,
        reply: oneshot::Sender<()>,
    },
    Prune,
    Exited(Option<i32>),
}

/// What other threads may read without asking the screen thread.
#[derive(Debug, Default)]
pub struct Live {
    pub title: Option<String>,
    pub attached: u32,
    pub program_status: Vec<ProgramStatus>,
}

/// Sends bytes to the program, such as answers to terminal queries.
pub type Respond = Box<dyn Fn(Vec<u8>) + Send>;

/// What changed, for the server's events.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Change {
    /// Something in [`Live`] changed.
    Live,
    /// The program ended, and the screen has taken it in.
    Exited,
}

/// Tells the server that something changed.
pub type Notify = Box<dyn Fn(Change) + Send>;

/// Passes a resume report (the text after `7577;`) to the server, which checks it.
pub type OnResume = Box<dyn Fn(Vec<u8>) + Send>;

/// How the screen reaches the program and the server.
pub struct Hooks {
    pub respond: Respond,
    pub notify: Notify,
    pub resume: OnResume,
}

impl Hooks {
    /// Hooks that go nowhere, for a terminal with no program.
    pub fn none() -> Self {
        Self {
            respond: Box::new(|_| {}),
            notify: Box::new(|_| {}),
            resume: Box::new(|_| {}),
        }
    }
}

#[derive(Clone)]
pub struct Screen {
    cmds: std::sync::mpsc::Sender<Cmd>,
    live: Arc<Mutex<Live>>,
}

impl Screen {
    /// Starts the screen thread. `history` is replayed first, without answering
    /// any queries in it. `exit` is set when the program has already ended.
    pub fn spawn(
        id: u32,
        cols: u16,
        rows: u16,
        history: Vec<u8>,
        exit: Option<Option<i32>>,
        hooks: Hooks,
    ) -> Result<Self> {
        let (cmds, rx) = std::sync::mpsc::channel();
        let live = Arc::new(Mutex::new(Live::default()));
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), String>>();
        let thread_live = live.clone();
        std::thread::Builder::new()
            .name(format!("screen-{id}"))
            .spawn(move || {
                let mut term = match new_terminal(cols, rows) {
                    Ok(term) => term,
                    Err(e) => {
                        let _ = ready_tx.send(Err(format!("{e:#}")));
                        return;
                    }
                };
                term.vt_write(&history);
                for event in term.events() {
                    if let Event::TitleChanged(title) = event {
                        thread_live.lock().unwrap().title = Some(title);
                    }
                }
                let mut thread = ScreenThread {
                    term,
                    live: thread_live,
                    respond: hooks.respond,
                    notify: hooks.notify,
                    resume: hooks.resume,
                    subscribers: Vec::new(),
                    filter: QueryFilter::default(),
                    book: StatusBook::default(),
                    exit,
                };
                // Rebuild what the programs reported from the kept output.
                let mut replay = QueryFilter::default();
                replay.filter(&history);
                thread.apply_signals(replay.take_signals(), false);
                if thread.exit.is_some() {
                    thread.book.end_activity();
                }
                thread.live.lock().unwrap().program_status = thread.book.list();
                let _ = ready_tx.send(Ok(()));
                thread.run(rx);
            })
            .context("cannot start a screen thread")?;
        ready_rx
            .recv()
            .map_err(|_| anyhow!("the screen thread stopped"))?
            .map_err(|e| anyhow!("cannot create a screen: {e}"))?;
        Ok(Self { cmds, live })
    }

    pub fn feed(&self, data: Vec<u8>) {
        let _ = self.cmds.send(Cmd::Feed(data));
    }

    pub fn resize(&self, cols: u16, rows: u16) {
        let _ = self.cmds.send(Cmd::Resize(cols, rows));
    }

    pub fn exited(&self, exit_code: Option<i32>) {
        let _ = self.cmds.send(Cmd::Exited(exit_code));
    }

    /// Drops clients that went away.
    pub fn prune(&self) {
        let _ = self.cmds.send(Cmd::Prune);
    }

    pub async fn read(
        &self,
        lines: Option<usize>,
        format: ReadFormat,
    ) -> Result<ReadResult, String> {
        let (reply, rx) = oneshot::channel();
        self.cmds
            .send(Cmd::Read {
                lines,
                format,
                reply,
            })
            .map_err(|_| "the screen is gone".to_owned())?;
        rx.await.map_err(|_| "the screen is gone".to_owned())?
    }

    /// Subscribes `tx`: it first receives a snapshot of the screen, with up to
    /// `history` lines of scrollback above it, then live output.
    pub async fn attach(&self, tx: mpsc::Sender<AttachMsg>, history: usize) {
        let (reply, rx) = oneshot::channel();
        if self.cmds.send(Cmd::Attach { tx, history, reply }).is_ok() {
            let _ = rx.await;
        }
    }

    pub fn title(&self) -> Option<String> {
        self.live.lock().unwrap().title.clone()
    }

    pub fn attached(&self) -> u32 {
        self.live.lock().unwrap().attached
    }

    pub fn program_status(&self) -> Vec<ProgramStatus> {
        self.live.lock().unwrap().program_status.clone()
    }
}

fn new_terminal(cols: u16, rows: u16) -> Result<Terminal> {
    let (cols, rows) = (cols.max(1), rows.max(1));
    let mut term = Terminal::new(TerminalOptions {
        cols,
        rows,
        max_scrollback: MAX_SCROLLBACK,
    })?;
    // Remember the cell size so size queries get answers.
    term.resize(cols, rows, CELL_WIDTH_PX, CELL_HEIGHT_PX)?;
    // ConPTY keeps its own screen with no history.
    #[cfg(windows)]
    term.set_resize_pull_scrollback(false)?;
    Ok(term)
}

struct ScreenThread {
    term: Terminal,
    live: Arc<Mutex<Live>>,
    respond: Respond,
    notify: Notify,
    resume: OnResume,
    subscribers: Vec<mpsc::Sender<AttachMsg>>,
    filter: QueryFilter,
    book: StatusBook,
    exit: Option<Option<i32>>,
}

impl ScreenThread {
    fn run(mut self, rx: std::sync::mpsc::Receiver<Cmd>) {
        while let Ok(cmd) = rx.recv() {
            match cmd {
                Cmd::Feed(data) => {
                    self.term.vt_write(&data);
                    self.drain_events();
                    let data = self.filter.filter(&data);
                    let signals = self.filter.take_signals();
                    if !signals.is_empty() && self.apply_signals(signals, true) {
                        self.publish_status();
                    }
                    if !data.is_empty() && !self.subscribers.is_empty() {
                        self.subscribers
                            .retain(|s| s.try_send(AttachMsg::Data(data.clone())).is_ok());
                        self.count();
                    }
                }
                Cmd::Resize(cols, rows) => {
                    let _ =
                        self.term
                            .resize(cols.max(1), rows.max(1), CELL_WIDTH_PX, CELL_HEIGHT_PX);
                    self.drain_events();
                }
                Cmd::Read {
                    lines,
                    format,
                    reply,
                } => {
                    let _ = reply.send(self.read(lines, format));
                }
                Cmd::Attach { tx, history, reply } => {
                    if tx.try_send(AttachMsg::Data(self.snapshot(history))).is_ok() {
                        match self.exit {
                            Some(code) => {
                                let _ = tx.try_send(AttachMsg::Exit(code));
                            }
                            None => self.subscribers.push(tx),
                        }
                    }
                    self.count();
                    let _ = reply.send(());
                }
                Cmd::Prune => {
                    self.subscribers.retain(|s| !s.is_closed());
                    self.count();
                }
                Cmd::Exited(code) => {
                    self.exit = Some(code);
                    for s in self.subscribers.drain(..) {
                        let _ = s.try_send(AttachMsg::Exit(code));
                    }
                    let mut live = self.live.lock().unwrap();
                    live.attached = 0;
                    if self.book.end_activity() {
                        live.program_status = self.book.list();
                    }
                    drop(live);
                    (self.notify)(Change::Exited);
                }
            }
        }
    }

    /// Handles what the program's output asked for, answering its queries.
    fn drain_events(&mut self) {
        for event in self.term.events() {
            match event {
                Event::PtyWrite(bytes) => (self.respond)(bytes),
                Event::TitleChanged(title) => {
                    let mut live = self.live.lock().unwrap();
                    if live.title.as_ref() != Some(&title) {
                        live.title = Some(title);
                        drop(live);
                        (self.notify)(Change::Live);
                    }
                }
                _ => {}
            }
        }
    }

    /// Acts on what the output asked of the server. `live` is false while
    /// replaying kept output, whose questions were answered long ago. Returns
    /// whether the programs' reports changed.
    fn apply_signals(&mut self, signals: Vec<Signal>, live: bool) -> bool {
        let now = now_millis();
        let mut changed = false;
        for signal in signals {
            changed |= match signal {
                Signal::Status { body, len } => self.book.apply(&body, len, now),
                Signal::StatusQuery => {
                    if live && self.exit.is_none() {
                        (self.respond)(STATUS_SUPPORTED.to_vec());
                    }
                    false
                }
                // Kept output is old: its reports were handled when they came.
                Signal::Resume(body) => {
                    if live && self.exit.is_none() {
                        (self.resume)(body);
                    }
                    false
                }
                Signal::Prompt => self.book.end_activity(),
                Signal::Reset => self.book.reset(),
            };
        }
        changed
    }

    fn publish_status(&self) {
        self.live.lock().unwrap().program_status = self.book.list();
        (self.notify)(Change::Live);
    }

    fn count(&self) {
        let attached = self.subscribers.len() as u32;
        let mut live = self.live.lock().unwrap();
        if live.attached != attached {
            live.attached = attached;
            drop(live);
            (self.notify)(Change::Live);
        }
    }

    /// Bytes that draw the current screen on a cleared terminal of the same size.
    /// Up to `history` lines of scrollback come first, pushed up into the
    /// client's own scrollback, so the screen is drawn from its top row.
    fn snapshot(&self, history: usize) -> Vec<u8> {
        let mut out = b"\x1b[0m\x1b[H\x1b[2J".to_vec();
        let cols = self.term.cols().unwrap_or(1).max(1);
        let rows = self.term.rows().unwrap_or(1).max(1);
        // A program using the whole screen has no scrollback of its own.
        let kept = self.term.scrollback_rows().unwrap_or(0);
        let take = history.min(kept);
        if take > 0 {
            let first = Point::History(PointCoordinate {
                x: 0,
                y: (kept - take) as u32,
            });
            let last = Point::History(PointCoordinate {
                x: cols - 1,
                y: (kept - 1) as u32,
            });
            let options = FormatterOptions::new()
                .with_format(Format::Vt)
                .with_trim(true);
            if let Some(mut bytes) = self.format_range(first, last, options) {
                while bytes.ends_with(b"\r\n") {
                    bytes.truncate(bytes.len() - 2);
                }
                out.extend_from_slice(&bytes);
                // As many new lines as the screen has rows: the history goes above
                // a blank screen, and the screen is drawn from the top.
                out.extend_from_slice(b"\x1b[0m");
                for _ in 0..rows {
                    out.extend_from_slice(b"\r\n");
                }
                out.extend_from_slice(b"\x1b[H");
            }
        }
        let first = Point::Active(PointCoordinate { x: 0, y: 0 });
        let last = Point::Active(PointCoordinate {
            x: cols - 1,
            y: u32::from(rows) - 1,
        });
        let options = FormatterOptions::new()
            .with_format(Format::Vt)
            .with_trim(true)
            .with_modes(true)
            .with_scrolling_region(true)
            .with_cursor(true)
            .with_style(true);
        if let Some(bytes) = self.format_range(first, last, options) {
            out.extend_from_slice(&bytes);
        }
        out
    }

    /// The rows from `first` to `last`, both included, in the given format.
    fn format_range(
        &self,
        first: Point,
        last: Point,
        options: FormatterOptions<'_, '_>,
    ) -> Option<Vec<u8>> {
        let start = self.term.grid_ref(first).ok()?;
        let end = self.term.grid_ref(last).ok()?;
        let range = Selection::new(start, end, false);
        let bytes = Formatter::new(&self.term, options.with_selection(&range))
            .and_then(|mut f| f.format_alloc())
            .ok()?;
        Some(bytes.to_vec())
    }

    fn read(&self, lines: Option<usize>, format: ReadFormat) -> Result<ReadResult, String> {
        let format = match format {
            ReadFormat::Text => Format::Plain,
            ReadFormat::Vt => Format::Vt,
        };
        let options = FormatterOptions::new().with_format(format).with_trim(true);
        let bytes = Formatter::new(&self.term, options)
            .and_then(|mut f| f.format_alloc())
            .map_err(|e| e.to_string())?;
        let text = String::from_utf8_lossy(&bytes);
        let mut all: Vec<&str> = text
            .split('\n')
            .map(|l| l.strip_suffix('\r').unwrap_or(l))
            .collect();
        while all.last().is_some_and(|l| l.trim().is_empty()) {
            all.pop();
        }
        if let Some(n) = lines {
            let start = all.len().saturating_sub(n);
            all.drain(..start);
        }
        let size = |r: ghostty_vt::error::Result<u16>| r.unwrap_or(0);
        Ok(ReadResult {
            text: all.join("\n"),
            cols: size(self.term.cols()),
            rows: size(self.term.rows()),
            cursor: Cursor {
                x: size(self.term.cursor_x()),
                y: size(self.term.cursor_y()),
            },
        })
    }
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::ProgramState;

    fn screen(
        cols: u16,
        rows: u16,
        history: &[u8],
    ) -> (Screen, std::sync::mpsc::Receiver<Vec<u8>>) {
        let (s, answers, _) = screen_with(cols, rows, history, None);
        (s, answers)
    }

    fn screen_with(
        cols: u16,
        rows: u16,
        history: &[u8],
        exit: Option<Option<i32>>,
    ) -> (
        Screen,
        std::sync::mpsc::Receiver<Vec<u8>>,
        std::sync::mpsc::Receiver<Change>,
    ) {
        let (tx, rx) = std::sync::mpsc::channel();
        let respond: Respond = Box::new(move |b| {
            let _ = tx.send(b);
        });
        let (changes_tx, changes) = std::sync::mpsc::channel();
        let notify: Notify = Box::new(move |c| {
            let _ = changes_tx.send(c);
        });
        let hooks = Hooks {
            respond,
            notify,
            resume: Box::new(|_| {}),
        };
        (
            Screen::spawn(1, cols, rows, history.to_vec(), exit, hooks).unwrap(),
            rx,
            changes,
        )
    }

    fn states(s: &Screen) -> Vec<ProgramState> {
        s.program_status().iter().map(|r| r.state).collect()
    }

    #[tokio::test]
    async fn status_reports_are_kept_and_answered() {
        let (s, answers, changes) = screen_with(20, 3, b"", None);
        s.feed(b"\x1b]7501;?\x1b\\".to_vec());
        s.feed(b"\x1b]7501;state=working:msg=aGk\x07".to_vec());
        s.read(None, ReadFormat::Text).await.unwrap();
        assert_eq!(answers.recv().unwrap(), STATUS_SUPPORTED);
        assert_eq!(states(&s), [ProgramState::Working]);
        assert_eq!(s.program_status()[0].msg.as_deref(), Some("hi"));
        assert_eq!(changes.try_recv(), Ok(Change::Live));
        // A new prompt ends what was working.
        s.feed(b"\x1b]7501;state=done:id=a\x07\x1b]133;A\x07".to_vec());
        s.read(None, ReadFormat::Text).await.unwrap();
        assert_eq!(states(&s), [ProgramState::Done]);
        // So does a full reset, for everything.
        s.feed(b"\x1bc".to_vec());
        s.read(None, ReadFormat::Text).await.unwrap();
        assert!(states(&s).is_empty());
    }

    #[tokio::test]
    async fn status_comes_back_from_kept_output() {
        let history = b"\x1b]7501;?\x07\x1b]7501;state=working\x07\x1b]7501;state=done:id=a\x07";
        let (s, answers, _) = screen_with(20, 3, history, None);
        assert_eq!(states(&s), [ProgramState::Working, ProgramState::Done]);
        // Old questions are not answered again.
        assert!(answers.try_recv().is_err());
        // For a program that has ended, only finished records remain.
        let (s, _, _) = screen_with(20, 3, history, Some(Some(0)));
        assert_eq!(states(&s), [ProgramState::Done]);
    }

    #[tokio::test]
    async fn the_end_of_the_program_ends_its_activity() {
        let (s, _, changes) = screen_with(20, 3, b"", None);
        s.feed(b"\x1b]7501;state=working\x07".to_vec());
        s.exited(Some(0));
        s.read(None, ReadFormat::Text).await.unwrap();
        assert!(states(&s).is_empty());
        assert_eq!(changes.try_recv(), Ok(Change::Live));
        assert_eq!(changes.try_recv(), Ok(Change::Exited));
    }

    #[tokio::test]
    async fn resume_reports_reach_the_server_once() {
        let (tx, reports) = std::sync::mpsc::channel();
        let hooks = Hooks {
            resume: Box::new(move |body| {
                let _ = tx.send(body);
            }),
            ..Hooks::none()
        };
        // A report in the kept output was handled when it came.
        let s = Screen::spawn(1, 20, 3, b"\x1b]7577;old\x07".to_vec(), None, hooks).unwrap();
        s.feed(b"\x1b]7577;new\x1b\\".to_vec());
        s.read(None, ReadFormat::Text).await.unwrap();
        assert_eq!(reports.try_recv().unwrap(), b"new");
        assert!(reports.try_recv().is_err());
    }

    #[tokio::test]
    async fn reads_text_and_unicode() {
        let (s, _) = screen(40, 5, b"");
        s.feed("hello ğüşİ 🙂 日本\r\nsecond".as_bytes().to_vec());
        let r = s.read(None, ReadFormat::Text).await.unwrap();
        assert_eq!(r.text, "hello ğüşİ 🙂 日本\nsecond");
        assert_eq!((r.cursor.x, r.cursor.y), (6, 1));
        let last = s.read(Some(1), ReadFormat::Text).await.unwrap();
        assert_eq!(last.text, "second");
    }

    #[tokio::test]
    async fn history_is_replayed_without_answering_queries() {
        let (s, answers) = screen(20, 3, b"old\x1b[6n");
        s.feed(b"\r\nnew\x1b[6n".to_vec());
        let r = s.read(None, ReadFormat::Text).await.unwrap();
        assert_eq!(r.text, "old\nnew");
        // Only the live query is answered.
        assert_eq!(answers.recv().unwrap(), b"\x1b[2;4R");
        assert!(answers.try_recv().is_err());
    }

    #[tokio::test]
    async fn attach_gets_snapshot_then_output() {
        let (s, answers) = screen(20, 3, b"before");
        let (tx, mut rx) = mpsc::channel(16);
        s.attach(tx, 0).await;
        let AttachMsg::Data(snapshot) = rx.recv().await.unwrap() else {
            panic!("expected a snapshot");
        };
        assert!(String::from_utf8_lossy(&snapshot).contains("before"));
        s.feed(b" after\x1b[6n".to_vec());
        let AttachMsg::Data(live) = rx.recv().await.unwrap() else {
            panic!("expected output");
        };
        // The screen answers the query; the client never sees it.
        assert_eq!(live, b" after");
        assert_eq!(answers.recv().unwrap(), b"\x1b[1;13R");
        assert_eq!(s.attached(), 1);
        s.exited(Some(3));
        assert!(matches!(rx.recv().await, Some(AttachMsg::Exit(Some(3)))));
    }

    /// The first frame an attaching client gets.
    async fn snapshot_of(s: &Screen, history: usize) -> Vec<u8> {
        let (tx, mut rx) = mpsc::channel(16);
        s.attach(tx, history).await;
        match rx.recv().await {
            Some(AttachMsg::Data(bytes)) => bytes,
            _ => panic!("expected a snapshot"),
        }
    }

    #[tokio::test]
    async fn snapshots_bring_the_history_asked_for() {
        let (s, _) = screen(20, 3, b"");
        let lines: Vec<String> = (1..=10).map(|i| format!("line {i}")).collect();
        s.feed(lines.join("\r\n").into_bytes());
        // Without history, only the screen.
        let (copy, _) = screen(20, 3, &snapshot_of(&s, 0).await);
        assert_eq!(
            copy.read(None, ReadFormat::Text).await.unwrap().text,
            "line 8\nline 9\nline 10"
        );
        // With it, the lines above the screen come first, as many as asked for.
        let (copy, _) = screen(20, 3, &snapshot_of(&s, 4).await);
        let r = copy.read(None, ReadFormat::Text).await.unwrap();
        assert_eq!(r.text, lines[3..].join("\n"));
        assert_eq!((r.cursor.x, r.cursor.y), (7, 2));
        // More than there is brings all of it.
        let (copy, _) = screen(20, 3, &snapshot_of(&s, 1000).await);
        assert_eq!(
            copy.read(None, ReadFormat::Text).await.unwrap().text,
            lines.join("\n")
        );
    }

    #[tokio::test]
    async fn snapshots_draw_the_screen_where_it_is() {
        // Blank rows under the cursor: what is typed next lands right after the text.
        let (s, _) = screen(20, 5, b"");
        s.feed(b"a\r\nb\r\nc\r\nd\r\ne\r\nf\r\ng\x1b[H\x1b[2Jtop".to_vec());
        for history in [0, 100] {
            let (copy, _) = screen(20, 5, &snapshot_of(&s, history).await);
            copy.feed(b"!".to_vec());
            let r = copy.read(None, ReadFormat::Text).await.unwrap();
            assert_eq!(
                r.text.lines().last(),
                Some("top!"),
                "history {history}: {:?}",
                r.text
            );
            assert_eq!((r.cursor.x, r.cursor.y), (4, 0));
        }
        // A program using the whole screen: nothing above it.
        let (s, _) = screen(20, 3, b"");
        s.feed(b"1\r\n2\r\n3\r\n4\r\n5\x1b[?1049h\x1b[Hfull".to_vec());
        let (copy, _) = screen(20, 3, &snapshot_of(&s, 100).await);
        copy.feed(b"!".to_vec());
        assert_eq!(
            copy.read(None, ReadFormat::Text).await.unwrap().text,
            "full!"
        );
    }

    #[tokio::test]
    async fn title_is_tracked() {
        let (s, _) = screen(20, 3, b"");
        s.feed(b"\x1b]0;my title\x07".to_vec());
        s.read(None, ReadFormat::Text).await.unwrap();
        assert_eq!(s.title().as_deref(), Some("my title"));
    }
}
