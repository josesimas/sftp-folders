//! Dialogs: the connection wizard, connection settings, and the questions
//! asked while connecting (password, unknown host key, ...).
//!
//! Every dialog runs in a short-lived child process: [`ask`] starts this
//! same executable with the `dialog` argument, sends it a [`Request`] as
//! JSON on standard input and reads a [`Response`] from its standard
//! output. The child calls [`serve`]. A GUI event loop wants the main
//! thread and cannot be started twice in one process on every platform;
//! a process per dialog sidesteps both, and lets several servers ask for
//! their passwords at the same time.

mod form;
mod prompter;
mod prompts;
mod text_field;

use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

use eframe::egui;
use serde::{Deserialize, Serialize};
use sf_config::Profile;

pub use prompter::DialogPrompter;

/// The argument that makes the executable show one dialog.
pub const DIALOG_ARG: &str = "dialog";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "dialog", rename_all = "snake_case")]
pub enum Request {
    /// New-connection wizard.
    NewConnection {
        /// Folder name to start from, if the folder was already named.
        name: Option<String>,
        /// Names already in use.
        taken: Vec<String>,
    },
    /// Settings of an existing connection.
    EditConnection {
        profile: Profile,
        /// Names used by other connections.
        taken: Vec<String>,
        /// A password or passphrase is stored in the keychain.
        has_secret: bool,
    },
    Secret {
        profile_name: String,
        /// "password" or "passphrase".
        what: String,
        /// Who or what it is for, e.g. `me@example.com` or a key file.
        subject: String,
        retry: bool,
        can_remember: bool,
    },
    HostKey {
        host: String,
        port: u16,
        algorithm: String,
        fingerprint: String,
    },
    Interactive {
        profile_name: String,
        name: String,
        instructions: String,
        questions: Vec<Question>,
    },
    Message {
        title: String,
        text: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Question {
    pub text: String,
    pub echo: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "answer", rename_all = "snake_case")]
pub enum Response {
    /// Closed or cancelled; also the answer to a `Message`.
    Cancelled,
    /// From either connection dialog.
    Connection {
        profile: Profile,
        /// Password or passphrase to store, if one was typed.
        secret: Option<String>,
        /// Remove the stored one.
        forget_secret: bool,
    },
    /// The user asked to delete the connection being edited.
    DeleteConnection,
    Secret {
        secret: String,
        remember: bool,
    },
    HostKey {
        trust: bool,
        remember: bool,
    },
    Interactive {
        answers: Vec<String>,
    },
}

/// What one dialog draws; it stores its answer in `done` and closes.
trait Dialog {
    fn title(&self) -> String;
    fn size(&self) -> [f32; 2];
    fn ui(&mut self, ui: &mut egui::Ui, done: &mut Option<Response>);
}

struct App {
    dialog: Box<dyn Dialog>,
    answer: Arc<Mutex<Option<Response>>>,
    focused: bool,
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        if !self.focused {
            // Started by a background process, the window may open behind
            // the file manager that caused it.
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Focus);
            self.focused = true;
        }
        let mut done = None;
        egui::CentralPanel::default().show(ui, |ui| {
            self.dialog.ui(ui, &mut done);
        });
        if ui.input(|i| i.key_pressed(egui::Key::Escape)) && done.is_none() {
            done = Some(Response::Cancelled);
        }
        if let Some(response) = done {
            *self.answer.lock().unwrap() = Some(response);
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }
}

/// Shows a dialog on this thread and returns the answer. Must be called on
/// the main thread, once per process.
pub fn show(request: Request) -> Response {
    let dialog: Box<dyn Dialog> = match request {
        Request::NewConnection { name, taken } => Box::new(form::Form::new_connection(name, taken)),
        Request::EditConnection {
            profile,
            taken,
            has_secret,
        } => Box::new(form::Form::edit(profile, taken, has_secret)),
        other => prompts::dialog(other),
    };

    let answer = Arc::new(Mutex::new(None));
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size(dialog.size())
            .with_resizable(false)
            .with_minimize_button(false)
            .with_maximize_button(false)
            .with_always_on_top(),
        centered: true,
        ..Default::default()
    };
    let title = dialog.title();
    let app = App {
        dialog,
        answer: answer.clone(),
        focused: false,
    };
    if let Err(e) = eframe::run_native(&title, options, Box::new(|_| Ok(Box::new(app)))) {
        eprintln!("could not show the dialog: {e}");
    }
    answer.lock().unwrap().take().unwrap_or(Response::Cancelled)
}

/// Child-process side: request on stdin, dialog, response on stdout.
pub fn serve() -> std::io::Result<()> {
    let mut input = String::new();
    std::io::stdin().read_to_string(&mut input)?;
    let request: Request = serde_json::from_str(&input)?;
    let response = show(request);
    let mut out = std::io::stdout().lock();
    serde_json::to_writer(&mut out, &response)?;
    out.flush()
}

/// Shows a dialog in a child process and waits for the answer. Blocks, so
/// not for async code: see [`DialogPrompter`].
pub fn ask(request: &Request) -> std::io::Result<Response> {
    let mut command = Command::new(std::env::current_exe()?);
    command
        .arg(DIALOG_ARG)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = command.spawn()?;
    {
        let mut stdin = child.stdin.take().expect("stdin is piped");
        serde_json::to_writer(&mut stdin, request)?;
    } // closing stdin tells the child the request is complete
    let output = child.wait_with_output()?;
    if output.stdout.is_empty() {
        // The dialog could not be shown at all (no display, for example).
        return Err(std::io::Error::other(format!(
            "the dialog process ended without an answer ({})",
            output.status
        )));
    }
    Ok(serde_json::from_slice(&output.stdout)?)
}

/// Shows an error or notice; returns when it is dismissed.
pub fn message(title: &str, text: &str) {
    let _ = ask(&Request::Message {
        title: title.to_owned(),
        text: text.to_owned(),
    });
}
