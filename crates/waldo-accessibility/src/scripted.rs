//! An accessibility bus a test scripts by hand, with one application of one
//! window that holds one text field with focus. Every call is answered from
//! the field as it then is, unless the test's script answers for it, so a
//! test decides which reply is late, missing, refused or overtaken by a
//! change of focus, and sees which calls were made.

use std::{
    os::{
        linux::net::SocketAddrExt as _,
        unix::net::{SocketAddr, UnixListener, UnixStream},
    },
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use atspi_common::{Interface, InterfaceSet, Role, State, StateSet};
use futures_lite::{StreamExt as _, future};
use waldo_endpoints::DesktopEndpoints;
use waldo_protocol::{LogicalSize, WindowCaptureCapability, WindowId, WindowState};
use zbus::{
    Connection, Guid, Message, MessageStream,
    connection::Builder,
    fdo,
    zvariant::{ObjectPath, Value},
};

const APPLICATION: &str = "/application";
const WINDOW: &str = "/window";
const FIELD: &str = "/field";
/// What the path of each thing embedded in the field begins with, before its
/// place among them.
const EMBEDDED: &str = "/field/embedded/";
const NAME: &str = ":1.9";
const TITLE: &str = "Scripted window";
const SIZE: (i32, i32) = (600, 400);

/// The field as the application has it.
#[derive(Clone, Debug)]
pub struct Field {
    pub text: String,
    /// The selection's ends in characters, equal at the caret where nothing
    /// is selected.
    pub selection: (i32, i32),
    pub focused: bool,
    /// Whether the window is the active one.
    pub active: bool,
    /// The toolkit the application says it is built with.
    pub toolkit: &'static str,
    /// Whether the field offers `EditableText`.
    pub editable_text: bool,
    pub password: bool,
    /// The identity its toolkit gives it, empty where it gives none.
    pub accessible_id: String,
    /// What is embedded in the field, for each `\u{fffc}` in its text.
    pub embedded: Vec<Embedded>,
}

/// A paragraph or a link embedded in the field's text.
#[derive(Clone, Debug)]
pub struct Embedded {
    pub text: String,
    /// Where the caret is in it, or -1 where it is not.
    pub caret: i32,
    /// What is selected in it.
    pub selection: Option<(i32, i32)>,
    pub role: Role,
}

/// What the script does with one call.
pub enum Answer {
    /// Answered from the field, which a call to change it changes.
    AsUsual,
    /// Answered as usual, though a call to change the field changes nothing.
    Unchanged,
    /// Never answered, as by an application stopped by SIGSTOP.
    Never,
    /// Never answered, though a call to change the field changes it.
    Unanswered,
    /// Answered with an error, having changed nothing.
    Error,
}

/// The script: given each call as `interface.member`, or
/// `interface.property` for a property read, the interface by its last name
/// alone, as in `Text.GetText` and `Text.CaretOffset`; with the field, which
/// it may change first.
pub type Script = dyn Fn(&str, &mut Field) -> Answer + Send + Sync;

struct Shared {
    field: Mutex<Field>,
    script: Box<Script>,
    calls: (Mutex<Vec<String>>, Condvar),
    closing: AtomicBool,
}

pub struct ScriptedBus {
    name: String,
    shared: Arc<Shared>,
    listener: Option<JoinHandle<()>>,
}

impl ScriptedBus {
    /// A bus whose field holds `text`, with the selection or caret at
    /// `selection`.
    pub fn start(
        text: &str,
        selection: (i32, i32),
        script: impl Fn(&str, &mut Field) -> Answer + Send + Sync + 'static,
    ) -> Self {
        static STARTED: AtomicU64 = AtomicU64::new(0);
        let name = format!(
            "waldo-scripted-bus-{}-{}",
            std::process::id(),
            STARTED.fetch_add(1, Ordering::Relaxed)
        );
        let listener = UnixListener::bind_addr(&address(&name)).expect("listen on a scripted bus");
        let shared = Arc::new(Shared {
            field: Mutex::new(Field {
                text: text.to_owned(),
                selection,
                focused: true,
                active: true,
                toolkit: "Scripted",
                editable_text: true,
                password: false,
                accessible_id: String::new(),
                embedded: Vec::new(),
            }),
            script: Box::new(script),
            calls: (Mutex::new(Vec::new()), Condvar::new()),
            closing: AtomicBool::new(false),
        });
        let accepted = Arc::clone(&shared);
        let bus = name.clone();
        let listener = thread::spawn(move || {
            for stream in listener.incoming() {
                if accepted.closing.load(Ordering::Relaxed) {
                    return;
                }
                let stream = stream.expect("accept a client of the scripted bus");
                let (shared, bus) = (Arc::clone(&accepted), bus.clone());
                // Ends when its client goes.
                thread::spawn(move || async_io::block_on(serve(stream, &shared, &bus)));
            }
        });
        Self {
            name,
            shared,
            listener: Some(listener),
        }
    }

    /// A desktop with this bus and nothing else.
    pub fn endpoints(&self) -> DesktopEndpoints {
        DesktopEndpoints::new(
            "unused".into(),
            "unused".into(),
            format!("unix:abstract={}", self.name),
        )
    }

    /// The application's window as Niri would list it.
    pub fn window(&self, id: &str) -> WindowState {
        WindowState {
            id: WindowId(id.into()),
            title: Some(TITLE.into()),
            application_id: None,
            pid: Some(std::process::id()),
            logical_bounds: None,
            logical_size: Some(LogicalSize {
                width: f64::from(SIZE.0),
                height: f64::from(SIZE.1),
            }),
            is_floating: false,
            capture: WindowCaptureCapability::default(),
            focused: true,
            workspace_id: None,
            output_id: None,
        }
    }

    pub fn field(&self) -> Field {
        self.shared.field.lock().unwrap().clone()
    }

    pub fn change(&self, change: impl FnOnce(&mut Field)) {
        change(&mut self.shared.field.lock().unwrap());
    }

    /// Every call made of the application so far, in order.
    pub fn calls(&self) -> Vec<String> {
        self.shared.calls.0.lock().unwrap().clone()
    }

    pub fn was_asked(&self, call: &str) -> bool {
        self.calls().iter().any(|made| made == call)
    }

    /// Waits until the application has received `call`.
    pub fn wait_for(&self, call: &str) {
        let (calls, received) = &self.shared.calls;
        let (calls, waited) = received
            .wait_timeout_while(calls.lock().unwrap(), Duration::from_secs(30), |calls| {
                !calls.iter().any(|made| made == call)
            })
            .unwrap();
        assert!(!waited.timed_out(), "{call} was never received: {calls:?}");
    }
}

impl Drop for ScriptedBus {
    fn drop(&mut self) {
        self.shared.closing.store(true, Ordering::Relaxed);
        let _ = UnixStream::connect_addr(&address(&self.name));
        if let Some(listener) = self.listener.take() {
            let _ = listener.join();
        }
    }
}

fn address(name: &str) -> SocketAddr {
    SocketAddr::from_abstract_name(name).expect("name a scripted bus")
}

async fn serve(stream: UnixStream, shared: &Shared, bus: &str) {
    // A message that arrives before the stream of them exists is lost, so
    // nothing is read from the socket until it does.
    let connection = Builder::unix_stream(stream)
        .server(Guid::generate())
        .expect("give the scripted bus an identity")
        .p2p()
        .internal_executor(false)
        .build()
        .await;
    // A client may go before it has introduced itself.
    let Ok(connection) = connection else { return };
    let mut messages = MessageStream::from(&connection);
    let answer = async {
        while let Some(Ok(message)) = messages.next().await {
            if message.message_type() == zbus::message::Type::MethodCall
                && reply(&connection, &message, shared, bus).await.is_err()
            {
                return;
            }
        }
    };
    let run = async {
        loop {
            connection.executor().tick().await;
        }
    };
    future::or(answer, run).await;
}

/// Answers one call as the message bus, the accessibility registry or the
/// application.
async fn reply(
    connection: &Connection,
    message: &Message,
    shared: &Shared,
    bus: &str,
) -> zbus::Result<()> {
    let header = message.header();
    let member = header.member().expect("a call names its method").as_str();
    let path = header.path().expect("a call names its object").as_str();
    let interface = header.interface().map_or("", |name| name.as_str());
    match (interface, member) {
        ("org.freedesktop.DBus", "Hello") => return connection.reply(&header, &":1.1").await,
        ("org.freedesktop.DBus", "GetConnectionUnixProcessID") => {
            return connection.reply(&header, &std::process::id()).await;
        }
        ("org.freedesktop.DBus", "ListNames") => {
            return connection.reply(&header, &vec![NAME]).await;
        }
        ("org.freedesktop.DBus", _) => return connection.reply(&header, &()).await,
        ("org.a11y.Bus", _) => {
            return connection
                .reply(&header, &format!("unix:abstract={bus}"))
                .await;
        }
        ("org.a11y.atspi.Accessible", "GetChildren") if !is_ours(path) => {
            return connection
                .reply(&header, &vec![reference(APPLICATION)])
                .await;
        }
        _ => {}
    }

    let body = message.body();
    let (interface, member) = if member == "Get" {
        body.deserialize::<(&str, &str)>()?
    } else {
        (interface, member)
    };
    let interface = interface.rsplit('.').next().unwrap_or_default();
    let call = format!("{interface}.{member}");
    let (answer, field) = {
        let mut field = shared.field.lock().unwrap();
        let answer = (shared.script)(&call, &mut field);
        if matches!(answer, Answer::AsUsual | Answer::Unanswered) {
            edit(&mut field, member, &body)?;
        }
        (answer, field.clone())
    };
    let (calls, received) = &shared.calls;
    calls.lock().unwrap().push(call.clone());
    received.notify_all();
    match answer {
        Answer::Never | Answer::Unanswered => return Ok(()),
        Answer::Error => {
            return connection
                .reply_dbus_error(&header, fdo::Error::Failed("scripted failure".into()))
                .await;
        }
        Answer::AsUsual | Answer::Unchanged => {}
    }

    if let Some(place) = path.strip_prefix(EMBEDDED) {
        let place: usize = place.parse().expect("a place among what is embedded");
        return reply_embedded(connection, message, &call, place, &field.embedded[place]).await;
    }
    let characters = field.text.chars().count() as i32;
    match (interface, member) {
        ("Hypertext", "GetLink") => {
            let index: i32 = body.deserialize()?;
            connection.reply(&header, &embedded_reference(index)).await
        }
        ("Accessible", "GetInterfaces") => {
            let mut interfaces = InterfaceSet::new(Interface::Accessible);
            if path != APPLICATION {
                interfaces.insert(Interface::Component);
            }
            if path == FIELD {
                interfaces.insert(Interface::Text);
                interfaces.insert(Interface::Action);
                if field.editable_text {
                    interfaces.insert(Interface::EditableText);
                }
            }
            connection.reply(&header, &interfaces).await
        }
        ("Accessible", "GetState") => {
            let mut states = StateSet::empty();
            if path == WINDOW && field.active {
                states.insert(State::Active);
            }
            if path == FIELD {
                states.insert(State::Editable);
                states.insert(State::Focusable);
                if field.focused {
                    states.insert(State::Focused);
                }
            }
            connection.reply(&header, &states).await
        }
        ("Accessible", "GetChildren") => {
            let children: Vec<_> = match path {
                APPLICATION => vec![reference(WINDOW)],
                WINDOW => vec![reference(FIELD)],
                _ => Vec::new(),
            };
            connection.reply(&header, &children).await
        }
        ("Accessible", "GetRoleName") => connection.reply(&header, &"entry").await,
        ("Accessible", "GetRole") => {
            let role = if field.password {
                Role::PasswordText
            } else {
                Role::Entry
            };
            connection.reply(&header, &role).await
        }
        ("Accessible", "Name") => {
            let name = if path == WINDOW { TITLE } else { "" };
            connection.reply(&header, &Value::from(name)).await
        }
        ("Application", "ToolkitName") => {
            connection.reply(&header, &Value::from(field.toolkit)).await
        }
        ("Accessible", "AccessibleId") => {
            let id = if path == FIELD {
                field.accessible_id.as_str()
            } else {
                ""
            };
            connection.reply(&header, &Value::from(id)).await
        }
        ("Action", "GetActions") => {
            let actions = [("activate", "Activates the field", "")];
            connection.reply(&header, &actions.as_slice()).await
        }
        ("Component", "GetExtents") => {
            connection
                .reply(&header, &(0_i32, 0_i32, SIZE.0, SIZE.1))
                .await
        }
        ("Text", "CharacterCount") => connection.reply(&header, &Value::from(characters)).await,
        ("Text", "CaretOffset") => {
            connection
                .reply(&header, &Value::from(field.selection.1))
                .await
        }
        ("Text", "GetNSelections") => {
            let selections = i32::from(field.selection.0 != field.selection.1);
            connection.reply(&header, &selections).await
        }
        ("Text", "GetSelection") => connection.reply(&header, &field.selection).await,
        ("Text", "GetText") => {
            let (start, end): (i32, i32) = body.deserialize()?;
            connection
                .reply(&header, &characters_between(&field.text, start, end))
                .await
        }
        (
            "Component" | "Text" | "EditableText",
            "GrabFocus" | "SetCaretOffset" | "InsertText" | "DeleteText" | "SetTextContents",
        )
        | ("Action", "DoAction") => connection.reply(&header, &true).await,
        _ => {
            connection
                .reply_dbus_error(&header, fdo::Error::NotSupported(call))
                .await
        }
    }
}

/// Answers `call` as the thing embedded in the field at `place`.
async fn reply_embedded(
    connection: &Connection,
    message: &Message,
    call: &str,
    place: usize,
    embedded: &Embedded,
) -> zbus::Result<()> {
    let header = message.header();
    match call {
        "Hyperlink.GetObject" => {
            let itself = embedded_reference(place as i32);
            connection.reply(&header, &itself).await
        }
        "Accessible.GetRole" => connection.reply(&header, &embedded.role).await,
        "Text.CharacterCount" => {
            let characters = embedded.text.chars().count() as i32;
            connection.reply(&header, &Value::from(characters)).await
        }
        "Text.CaretOffset" => {
            connection
                .reply(&header, &Value::from(embedded.caret))
                .await
        }
        "Text.GetNSelections" => {
            let selections = i32::from(embedded.selection.is_some());
            connection.reply(&header, &selections).await
        }
        "Text.GetSelection" => {
            let selection = embedded.selection.unwrap_or_default();
            connection.reply(&header, &selection).await
        }
        "Text.GetText" => {
            let (start, end): (i32, i32) = message.body().deserialize()?;
            connection
                .reply(&header, &characters_between(&embedded.text, start, end))
                .await
        }
        _ => {
            connection
                .reply_dbus_error(&header, fdo::Error::NotSupported(call.to_owned()))
                .await
        }
    }
}

fn embedded_reference(place: i32) -> (&'static str, ObjectPath<'static>) {
    let path = format!("{EMBEDDED}{place}");
    (NAME, ObjectPath::try_from(path).expect("a path of digits"))
}

/// Makes the change `member` asks for, where it is one.
fn edit(field: &mut Field, member: &str, body: &zbus::message::Body) -> zbus::Result<()> {
    let length = |text: &str| text.chars().count() as i32;
    match member {
        "InsertText" => {
            let (at, text, _): (i32, String, i32) = body.deserialize()?;
            let end = length(&field.text);
            field.text = [
                &characters_between(&field.text, 0, at),
                &text,
                &characters_between(&field.text, at, end),
            ]
            .map(String::as_str)
            .concat();
        }
        "DeleteText" => {
            let (from, to): (i32, i32) = body.deserialize()?;
            let end = length(&field.text);
            field.text = characters_between(&field.text, 0, from)
                + &characters_between(&field.text, to, end);
            field.selection = (from, from);
        }
        "SetTextContents" => field.text = body.deserialize()?,
        "SetCaretOffset" => {
            let caret: i32 = body.deserialize()?;
            field.selection = (caret, caret);
        }
        "GrabFocus" => field.focused = true,
        _ => {}
    }
    Ok(())
}

fn characters_between(text: &str, start: i32, end: i32) -> String {
    let (start, end) = (start.max(0) as usize, end.max(0) as usize);
    text.chars().take(end).skip(start).collect()
}

fn is_ours(path: &str) -> bool {
    [APPLICATION, WINDOW, FIELD].contains(&path) || path.starts_with(EMBEDDED)
}

fn reference(path: &'static str) -> (&'static str, ObjectPath<'static>) {
    (NAME, ObjectPath::from_static_str_unchecked(path))
}
