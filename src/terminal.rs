use crossterm::cursor::{Hide, MoveTo, Show};
use crossterm::event::{
    self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEventKind, KeyModifiers,
};
use crossterm::style::{Attribute, Color, ContentStyle, PrintStyledContent};
use crossterm::terminal::{self, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen};
use crossterm::{execute, queue};
use mlua::{
    AnyUserData, Function, Lua, LuaSerdeExt, Result, Table, UserData, UserDataFields,
    UserDataMethods, Value, Variadic,
};
use rexipe::commands::RuntimePaths;
use std::cell::Cell;
use std::io::{self, BufWriter, Read, Stdout, Write};
use std::process::{Child, Command, Stdio};
use std::rc::Rc;
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError};
use std::time::Duration;
use unicode_width::UnicodeWidthChar;

struct Screen;

impl Screen {
    fn enter() -> io::Result<Self> {
        terminal::enable_raw_mode()?;
        let screen = Self;
        execute!(
            io::stdout(),
            EnterAlternateScreen,
            Hide,
            EnableBracketedPaste
        )?;
        Ok(screen)
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        let _ = execute!(
            io::stdout(),
            DisableBracketedPaste,
            Show,
            LeaveAlternateScreen
        );
        let _ = terminal::disable_raw_mode();
    }
}

struct Span(mlua::String, ContentStyle);
impl UserData for Span {}

fn style(spec: Table) -> Result<ContentStyle> {
    fn color(value: String) -> Option<Color> {
        Some(match value.as_str() {
            "cyan" => Color::Cyan,
            "green" => Color::Green,
            "yellow" => Color::Yellow,
            "red" => Color::Red,
            hex => {
                let rgb = u32::from_str_radix(hex.strip_prefix('#')?, 16).ok()?;
                Color::Rgb {
                    r: (rgb >> 16) as u8,
                    g: (rgb >> 8) as u8,
                    b: rgb as u8,
                }
            }
        })
    }
    let mut style = ContentStyle {
        foreground_color: spec.get::<Option<String>>("fg")?.and_then(color),
        background_color: spec.get::<Option<String>>("bg")?.and_then(color),
        ..ContentStyle::default()
    };
    if spec.get::<Option<bool>>("bold")? == Some(true) {
        style.attributes.set(Attribute::Bold);
    }
    if spec.get::<Option<bool>>("dim")? == Some(true) {
        style.attributes.set(Attribute::Dim);
    }
    Ok(style)
}

struct Frame {
    width: u16,
    height: u16,
    out: BufWriter<Stdout>,
}

impl UserData for Frame {
    fn add_fields<F: UserDataFields<Self>>(fields: &mut F) {
        fields.add_field_method_get("width", |_, frame| Ok(frame.width));
        fields.add_field_method_get("height", |_, frame| Ok(frame.height));
    }

    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method_mut(
            "print",
            |_, frame, (x, y, spans): (u16, u16, Variadic<Value>)| {
                if x == 0 || y == 0 || x > frame.width || y > frame.height {
                    return Ok(());
                }
                let mut room = usize::from(frame.width - x + 1);
                queue!(frame.out, MoveTo(x - 1, y - 1)).map_err(mlua::Error::external)?;
                for value in spans {
                    let (text, style) = match value {
                        Value::String(text) => (text, ContentStyle::default()),
                        Value::UserData(value) => {
                            let span = value.borrow::<Span>()?;
                            (span.0.clone(), span.1)
                        }
                        _ => return Err(mlua::Error::runtime("expected text or a styled span")),
                    };
                    let text = text.to_str()?;
                    let mut end = 0;
                    for (offset, ch) in text.char_indices() {
                        let Some(width) = ch.width() else { break };
                        if width > room {
                            break;
                        }
                        room -= width;
                        end = offset + ch.len_utf8();
                    }
                    queue!(frame.out, PrintStyledContent(style.apply(&text[..end])))
                        .map_err(mlua::Error::external)?;
                    if end != text.len() {
                        break;
                    }
                }
                Ok(())
            },
        );
    }
}

#[derive(Clone, Copy)]
enum Stream {
    Stdout,
    Stderr,
}

struct Job {
    child: Child,
    write: bool,
    cancelled: Rc<Cell<bool>>,
    rx: Receiver<(Stream, Vec<u8>)>,
    stdout: Function,
    stderr: Function,
    finish: Function,
}

fn read_pipe(mut pipe: impl Read, stream: Stream, tx: SyncSender<(Stream, Vec<u8>)>) {
    let mut buf = [0; 8192];
    while let Ok(n) = pipe.read(&mut buf) {
        if n == 0 || tx.send((stream, buf[..n].to_vec())).is_err() {
            break;
        }
    }
}

impl Job {
    fn start(
        argv: Vec<String>,
        write: bool,
        stdout: Function,
        stderr: Function,
        finish: Function,
    ) -> io::Result<Self> {
        let mut command = Command::new(&argv[0]);
        command
            .args(&argv[1..])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        let mut child = command.spawn()?;
        let (tx, rx) = mpsc::sync_channel(16);
        let out = child.stdout.take().unwrap();
        let err = child.stderr.take().unwrap();
        let err_tx = tx.clone();
        std::thread::spawn(move || read_pipe(out, Stream::Stdout, tx));
        std::thread::spawn(move || read_pipe(err, Stream::Stderr, err_tx));
        Ok(Self {
            child,
            write,
            cancelled: Rc::new(Cell::new(false)),
            rx,
            stdout,
            stderr,
            finish,
        })
    }

    fn interrupt(&mut self) {
        #[cfg(unix)]
        unsafe {
            libc::kill(-(self.child.id() as libc::pid_t), libc::SIGTERM);
        }
        #[cfg(not(unix))]
        let _ = self.child.kill();
    }

    fn pump(&mut self, lua: &Lua) -> Result<Option<bool>> {
        if self.cancelled.replace(false) {
            self.interrupt();
        }
        for _ in 0..16 {
            match self.rx.try_recv() {
                Ok((stream, data)) => {
                    let callback = match stream {
                        Stream::Stdout => &self.stdout,
                        Stream::Stderr => &self.stderr,
                    };
                    callback.call::<()>(lua.create_string(data)?)?;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    return self
                        .child
                        .try_wait()
                        .map(|status| status.map(|status| status.success()))
                        .map_err(mlua::Error::external)
                }
            }
        }
        Ok(None)
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        if !self.write && self.child.try_wait().ok().flatten().is_none() {
            self.interrupt();
        }
    }
}

fn key_event(lua: &Lua, key: &'static str, text: Option<&str>) -> Result<Table> {
    let event = lua.create_table()?;
    event.set("key", key)?;
    if let Some(text) = text {
        if key.is_empty() {
            event.set("key", text)?;
        }
        event.set("text", text)?;
    }
    Ok(event)
}

fn input(lua: &Lua, event: Event) -> Result<Option<Table>> {
    let (key, text) = match event {
        Event::Paste(text) => return key_event(lua, "paste", Some(&text)).map(Some),
        Event::Key(key) if key.kind != KeyEventKind::Release => match key.code {
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => ("ctrl+c", None),
            _ if key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER) =>
            {
                return Ok(None)
            }
            KeyCode::Char(' ') => ("space", Some(' ')),
            KeyCode::Char(ch) => ("", Some(ch)),
            KeyCode::Enter => ("enter", None),
            KeyCode::Esc => ("esc", None),
            KeyCode::Backspace => ("backspace", None),
            KeyCode::Tab | KeyCode::BackTab => ("tab", None),
            KeyCode::Up => ("up", None),
            KeyCode::Down => ("down", None),
            KeyCode::Home => ("home", None),
            KeyCode::End => ("end", None),
            _ => return Ok(None),
        },
        _ => return Ok(None),
    };
    let mut buf = [0; 4];
    key_event(lua, key, text.map(|ch| &*ch.encode_utf8(&mut buf))).map(Some)
}

pub fn run(paths: &RuntimePaths) -> Result<()> {
    use mlua::Error;
    use std::cell::RefCell;

    let lua = Lua::new();
    let jobs = Rc::new(RefCell::new(None::<Job>));
    let dirty = Rc::new(Cell::new(true));
    let quit = Rc::new(Cell::new(false));
    let (globals, rex, host, settings) = (
        lua.globals(),
        lua.create_table()?,
        lua.create_table()?,
        lua.create_table()?,
    );
    let exe = std::env::current_exe().map_err(Error::external)?;
    for (name, path) in [
        ("rexipe_bin", &exe),
        ("config_path", &paths.config_path),
        ("lockfile_path", &paths.lockfile_path),
        ("data_dir", &paths.data_dir),
    ] {
        settings.set(
            name,
            path.to_str()
                .ok_or_else(|| mlua::Error::runtime("the Manager requires UTF-8 paths"))?,
        )?;
    }
    settings.set("config_readonly", paths.config_readonly())?;
    settings.set("lockfile_readonly", paths.lockfile_readonly())?;
    rex.set("settings", settings)?;
    let tui = lua.create_table()?;
    tui.set(
        "style",
        lua.create_function(|lua, spec: Table| {
            let style = style(spec)?;
            lua.create_function(move |_, text: mlua::String| Ok(Span(text, style)))
        })?,
    )?;
    rex.set("tui", tui)?;
    let json = lua.create_table()?;
    json.set(
        "decode",
        lua.create_function(|lua, line: mlua::String| {
            let value: serde_json::Value =
                serde_json::from_slice(&line.as_bytes()).map_err(Error::external)?;
            lua.to_value_with(
                &value,
                mlua::SerializeOptions::new().serialize_unit_to_null(false),
            )
        })?,
    )?;
    rex.set("json", json)?;
    globals.set("rex", rex)?;

    let queue = Rc::clone(&jobs);
    host.set(
        "start",
        lua.create_function(
            move |lua,
                  (argv, write, stdout, stderr, finish): (
                Vec<String>,
                bool,
                Function,
                Function,
                Function,
            )| {
                let job = match Job::start(argv, write, stdout, stderr, finish.clone()) {
                    Ok(job) => job,
                    Err(err) => return Ok((None, Some(err.to_string()))),
                };
                let cancel = Rc::clone(&job.cancelled);
                let handle = lua.create_table()?;
                handle.set(
                    "kill",
                    lua.create_function(move |_, _: Table| {
                        cancel.set(true);
                        Ok(())
                    })?,
                )?;
                queue.replace(Some(job));
                Ok((Some(handle), None))
            },
        )?,
    )?;
    let closing = Rc::clone(&quit);
    let close_terminal = lua.create_function(move |_, _: Table| {
        closing.set(true);
        Ok(())
    })?;
    globals.set("rexipe_terminal", host)?;
    let manager: Table = lua
        .load(include_str!("../lua/rexipe_manager.lua"))
        .set_name("rexipe_manager.lua")
        .eval()?;
    let app = lua.create_table()?;
    app.set("state", lua.create_table()?)?;
    app.set("close", close_terminal)?;
    app.set("cache", lua.create_table()?)?;
    let redraw = Rc::clone(&dirty);
    app.set(
        "redraw",
        lua.create_function(move |_, _: Table| {
            redraw.set(true);
            Ok(())
        })?,
    )?;
    let frame: AnyUserData = lua.create_userdata(Frame {
        width: 0,
        height: 0,
        out: BufWriter::new(io::stdout()),
    })?;
    let (create, draw, key, close): (Function, Function, Function, Function) = (
        manager.get("create")?,
        manager.get("draw")?,
        manager.get("key")?,
        manager.get("close")?,
    );
    let screen = Screen::enter().map_err(Error::external)?;
    let result = (|| -> Result<()> {
        create.call::<()>(app.clone())?;
        while !quit.get() {
            let completed = match jobs.borrow_mut().as_mut() {
                Some(job) => job.pump(&lua)?,
                None => None,
            };
            if let Some(ok) = completed {
                let job = jobs.take().unwrap();
                let result = lua.create_table()?;
                result.set("ok", ok)?;
                job.finish.call::<()>(result)?;
            }
            if dirty.replace(false) {
                {
                    let mut frame = frame.borrow_mut::<Frame>()?;
                    (frame.width, frame.height) = terminal::size().map_err(Error::external)?;
                    queue!(frame.out, Clear(ClearType::All)).map_err(Error::external)?;
                }
                draw.call::<()>((app.clone(), frame.clone()))?;
                frame
                    .borrow_mut::<Frame>()?
                    .out
                    .flush()
                    .map_err(Error::external)?;
            }
            if event::poll(Duration::from_millis(25)).map_err(Error::external)? {
                let event = event::read().map_err(Error::external)?;
                if let Some(event) = input(&lua, event)? {
                    key.call::<()>((app.clone(), event))?;
                }
                dirty.set(true);
            }
        }
        Ok(())
    })();
    let closed = close.call::<()>(app);
    jobs.take();
    drop(screen);
    result.and(closed)?;
    if let (Some(rex), Some(block)) = (
        std::env::var_os("REXIPE_FALLBACK_REX"),
        std::env::var_os("REX_BLOCK"),
    ) {
        // Rex preview.4 leaves exited terminals in floating layers.
        let status = Command::new(rex)
            .args(["--autostart=false", "block", "close", "-s"])
            .arg(&block)
            .arg(&block)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .status()
            .map_err(Error::external)?;
        if !status.success() {
            return Err(Error::runtime("Rex could not close the Manager terminal"));
        }
    }
    Ok(())
}
