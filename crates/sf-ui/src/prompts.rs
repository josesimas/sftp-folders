//! The small dialogs asked while connecting.

use eframe::egui;

use crate::{Dialog, Question, Request, Response};

pub(crate) fn dialog(request: Request) -> Box<dyn Dialog> {
    match request {
        Request::Secret {
            profile_name,
            what,
            subject,
            retry,
            can_remember,
        } => Box::new(SecretDialog {
            profile_name,
            what,
            subject,
            retry,
            can_remember,
            secret: String::new(),
            remember: can_remember,
            first_frame: true,
        }),
        Request::HostKey {
            host,
            port,
            algorithm,
            fingerprint,
        } => Box::new(HostKeyDialog {
            host,
            port,
            algorithm,
            fingerprint,
        }),
        Request::Interactive {
            profile_name,
            name,
            instructions,
            questions,
        } => Box::new(InteractiveDialog {
            profile_name,
            name,
            instructions,
            answers: vec![String::new(); questions.len()],
            questions,
            first_frame: true,
        }),
        Request::Message { title, text } => Box::new(MessageDialog { title, text }),
        Request::NewConnection { .. } | Request::EditConnection { .. } => {
            unreachable!("connection dialogs are built by the form module")
        }
    }
}

fn enter_pressed(ui: &egui::Ui) -> bool {
    ui.input(|i| i.key_pressed(egui::Key::Enter))
}

/// Buttons in the bottom-right corner; returns (confirmed, cancelled).
fn ok_cancel(ui: &mut egui::Ui, ok: &str) -> (bool, bool) {
    let mut result = (false, false);
    ui.with_layout(egui::Layout::bottom_up(egui::Align::Max), |ui| {
        ui.horizontal(|ui| {
            result.1 = ui.button("Cancel").clicked();
            result.0 = ui.button(ok).clicked();
        });
    });
    result
}

struct SecretDialog {
    profile_name: String,
    what: String,
    subject: String,
    retry: bool,
    can_remember: bool,
    secret: String,
    remember: bool,
    first_frame: bool,
}

impl Dialog for SecretDialog {
    fn title(&self) -> String {
        format!("{} - {}", self.profile_name, capitalized(&self.what))
    }

    fn size(&self) -> [f32; 2] {
        [400.0, 190.0]
    }

    fn ui(&mut self, ui: &mut egui::Ui, done: &mut Option<Response>) {
        ui.heading(format!("Connect to {}", self.profile_name));
        ui.add_space(6.0);
        ui.label(format!("{} for {}:", capitalized(&self.what), self.subject));
        let field = ui.add(
            egui::TextEdit::singleline(&mut self.secret)
                .password(true)
                .desired_width(f32::INFINITY),
        );
        if self.first_frame {
            field.request_focus();
            self.first_frame = false;
        }
        if self.retry {
            ui.colored_label(
                ui.visuals().error_fg_color,
                format!("That {} was not accepted. Try again.", self.what),
            );
        }
        if self.can_remember {
            ui.checkbox(&mut self.remember, "Remember it in the keychain");
        }
        let (ok, cancel) = ok_cancel(ui, "Connect");
        if ok || (enter_pressed(ui) && !self.secret.is_empty()) {
            *done = Some(Response::Secret {
                secret: std::mem::take(&mut self.secret),
                remember: self.remember && self.can_remember,
            });
        } else if cancel {
            *done = Some(Response::Cancelled);
        }
    }
}

struct HostKeyDialog {
    host: String,
    port: u16,
    algorithm: String,
    fingerprint: String,
}

impl Dialog for HostKeyDialog {
    fn title(&self) -> String {
        format!("{} - Unknown server", self.host)
    }

    fn size(&self) -> [f32; 2] {
        [520.0, 250.0]
    }

    fn ui(&mut self, ui: &mut egui::Ui, done: &mut Option<Response>) {
        ui.heading("This server has not been seen before");
        ui.add_space(6.0);
        ui.label(format!(
            "{}:{} identifies itself with this {} key:",
            self.host, self.port, self.algorithm
        ));
        ui.add_space(4.0);
        ui.add(
            egui::Label::new(egui::RichText::new(&self.fingerprint).monospace()).selectable(true),
        );
        ui.add_space(4.0);
        ui.label(
            "If you have the server's fingerprint from its administrator, compare the \
             two. Trusting a wrong key lets someone else read your password and files.",
        );
        ui.with_layout(egui::Layout::bottom_up(egui::Align::Max), |ui| {
            ui.horizontal(|ui| {
                if ui.button("Cancel").clicked() {
                    *done = Some(Response::HostKey {
                        trust: false,
                        remember: false,
                    });
                }
                if ui.button("Trust once").clicked() {
                    *done = Some(Response::HostKey {
                        trust: true,
                        remember: false,
                    });
                }
                if ui.button("Trust and remember").clicked() {
                    *done = Some(Response::HostKey {
                        trust: true,
                        remember: true,
                    });
                }
            });
        });
    }
}

struct InteractiveDialog {
    profile_name: String,
    name: String,
    instructions: String,
    questions: Vec<Question>,
    answers: Vec<String>,
    first_frame: bool,
}

impl Dialog for InteractiveDialog {
    fn title(&self) -> String {
        format!("{} - Sign in", self.profile_name)
    }

    fn size(&self) -> [f32; 2] {
        let lines = self.instructions.lines().count() as f32;
        [
            440.0,
            130.0 + 18.0 * lines + 48.0 * self.questions.len() as f32,
        ]
    }

    fn ui(&mut self, ui: &mut egui::Ui, done: &mut Option<Response>) {
        let heading = if self.name.trim().is_empty() {
            format!("Sign in to {}", self.profile_name)
        } else {
            self.name.clone()
        };
        ui.heading(heading);
        if !self.instructions.trim().is_empty() {
            ui.label(self.instructions.trim());
        }
        ui.add_space(6.0);
        for (i, (question, answer)) in self.questions.iter().zip(&mut self.answers).enumerate() {
            ui.label(question.text.trim());
            let field = ui.add(
                egui::TextEdit::singleline(answer)
                    .password(!question.echo)
                    .desired_width(f32::INFINITY),
            );
            if i == 0 && self.first_frame {
                field.request_focus();
            }
        }
        self.first_frame = false;
        let (ok, cancel) = ok_cancel(ui, "Continue");
        // With several questions Enter moves on naturally via Tab; only a
        // single-question round is submitted by Enter.
        if ok || (enter_pressed(ui) && self.questions.len() <= 1) {
            *done = Some(Response::Interactive {
                answers: std::mem::take(&mut self.answers),
            });
        } else if cancel {
            *done = Some(Response::Cancelled);
        }
    }
}

struct MessageDialog {
    title: String,
    text: String,
}

impl Dialog for MessageDialog {
    fn title(&self) -> String {
        self.title.clone()
    }

    fn size(&self) -> [f32; 2] {
        let lines = (self.text.len() as f32 / 60.0).ceil() + self.text.lines().count() as f32;
        [460.0, 110.0 + 18.0 * lines]
    }

    fn ui(&mut self, ui: &mut egui::Ui, done: &mut Option<Response>) {
        ui.heading(&self.title);
        ui.add_space(6.0);
        ui.label(&self.text);
        ui.with_layout(egui::Layout::bottom_up(egui::Align::Max), |ui| {
            if ui.button("   OK   ").clicked() || enter_pressed(ui) {
                *done = Some(Response::Cancelled);
            }
        });
    }
}

fn capitalized(word: &str) -> String {
    let mut chars = word.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}
