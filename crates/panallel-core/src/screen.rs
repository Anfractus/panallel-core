//! A terminal's screen, kept up to date on its own thread.
//!
//! The screen engine is not thread-safe, so each terminal's engine lives on a
//! dedicated thread and is reached through messages. The thread also passes
//! output to attached clients, in order, right after the snapshot they start
//! from, so a client never misses or repeats a byte.
//!
//! The screen answers every query the program asks its terminal; clients get
//! the output without the queries (see [`crate::vtfilter`]).

use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, anyhow};
use ghostty_vt::fmt::{Format, Formatter, FormatterOptions};
use ghostty_vt::{Event, Terminal, TerminalOptions};
use tokio::sync::{mpsc, oneshot};

use crate::protocol::{Cursor, ReadFormat, ReadResult};
use crate::vtfilter::QueryFilter;

/// History kept per terminal, in bytes of screen memory.
const MAX_SCROLLBACK: usize = 4 << 20;
/// Cell size reported to programs that ask for pixel sizes.
const CELL_WIDTH_PX: u32 = 8;
const CELL_HEIGHT_PX: u32 = 16;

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
}

/// Sends bytes to the program, such as answers to terminal queries.
pub type Respond = Box<dyn Fn(Vec<u8>) + Send>;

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
        respond: Respond,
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
                let _ = ready_tx.send(Ok(()));
                ScreenThread {
                    term,
                    live: thread_live,
                    respond,
                    subscribers: Vec::new(),
                    filter: QueryFilter::default(),
                    exit,
                }
                .run(rx);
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

    /// Subscribes `tx`: it first receives a snapshot of the screen, then live output.
    pub async fn attach(&self, tx: mpsc::Sender<AttachMsg>) {
        let (reply, rx) = oneshot::channel();
        if self.cmds.send(Cmd::Attach { tx, reply }).is_ok() {
            let _ = rx.await;
        }
    }

    pub fn title(&self) -> Option<String> {
        self.live.lock().unwrap().title.clone()
    }

    pub fn attached(&self) -> u32 {
        self.live.lock().unwrap().attached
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
    subscribers: Vec<mpsc::Sender<AttachMsg>>,
    filter: QueryFilter,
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
                Cmd::Attach { tx, reply } => {
                    if tx.try_send(AttachMsg::Data(self.snapshot())).is_ok() {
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
                    self.count();
                }
            }
        }
    }

    /// Handles what the program's output asked for, answering its queries.
    fn drain_events(&mut self) {
        for event in self.term.events() {
            match event {
                Event::PtyWrite(bytes) => (self.respond)(bytes),
                Event::TitleChanged(title) => self.live.lock().unwrap().title = Some(title),
                _ => {}
            }
        }
    }

    fn count(&self) {
        self.live.lock().unwrap().attached = self.subscribers.len() as u32;
    }

    /// Bytes that draw the current screen on a cleared terminal of the same size.
    fn snapshot(&self) -> Vec<u8> {
        let mut out = b"\x1b[0m\x1b[H\x1b[2J".to_vec();
        let options = FormatterOptions::new()
            .with_format(Format::Vt)
            .with_trim(true)
            .with_modes(true)
            .with_scrolling_region(true)
            .with_cursor(true)
            .with_style(true);
        if let Ok(bytes) = Formatter::new(&self.term, options).and_then(|mut f| f.format_alloc()) {
            out.extend_from_slice(&bytes);
        }
        out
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

#[cfg(test)]
mod tests {
    use super::*;

    fn screen(
        cols: u16,
        rows: u16,
        history: &[u8],
    ) -> (Screen, std::sync::mpsc::Receiver<Vec<u8>>) {
        let (tx, rx) = std::sync::mpsc::channel();
        let respond: Respond = Box::new(move |b| {
            let _ = tx.send(b);
        });
        (
            Screen::spawn(1, cols, rows, history.to_vec(), None, respond).unwrap(),
            rx,
        )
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
        s.attach(tx).await;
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

    #[tokio::test]
    async fn title_is_tracked() {
        let (s, _) = screen(20, 3, b"");
        s.feed(b"\x1b]0;my title\x07".to_vec());
        s.read(None, ReadFormat::Text).await.unwrap();
        assert_eq!(s.title().as_deref(), Some("my title"));
    }
}
