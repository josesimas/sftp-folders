//! The connection form: a three-step wizard for a new connection, one page
//! of settings for an existing one.

use std::path::PathBuf;

use eframe::egui;
use sf_config::{FtpSecurity, Profile, Protocol, SftpAuth};

use crate::{Dialog, Response};

const STEPS: [&str; 3] = ["Server", "Sign in", "Options"];
const LABEL_WIDTH: f32 = 120.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Auth {
    Password,
    Key,
    Agent,
    Interactive,
}

impl Auth {
    fn label(self) -> &'static str {
        match self {
            Auth::Password => "Password",
            Auth::Key => "Private key file",
            Auth::Agent => "SSH agent",
            Auth::Interactive => "Keyboard-interactive (one-time codes)",
        }
    }
}

pub(crate) struct Form {
    is_new: bool,
    step: usize,
    /// Identity and anything the form does not edit.
    base: Profile,
    name: String,
    protocol: Protocol,
    host: String,
    port: String,
    username: String,
    auth: Auth,
    key_path: String,
    secret: String,
    save_secret: bool,
    has_secret: bool,
    forget_secret: bool,
    initial_path: String,
    keepalive: String,
    ftp_security: FtpSecurity,
    ftp_passive: bool,
    accept_invalid_certs: bool,
    taken: Vec<String>,
    error: Option<String>,
    confirm_delete: bool,
    first_frame: bool,
}

impl Form {
    pub fn new_connection(name: Option<String>, taken: Vec<String>) -> Self {
        let mut form = Self::edit(Profile::new("", Protocol::Sftp, ""), taken, false);
        form.is_new = true;
        form.name = name.unwrap_or_default();
        form
    }

    pub fn edit(profile: Profile, taken: Vec<String>, has_secret: bool) -> Self {
        let (auth, key_path) = match &profile.sftp.auth {
            SftpAuth::Password => (Auth::Password, String::new()),
            SftpAuth::PublicKey { key_path } => (Auth::Key, key_path.display().to_string()),
            SftpAuth::Agent => (Auth::Agent, String::new()),
            SftpAuth::KeyboardInteractive => (Auth::Interactive, String::new()),
        };
        Self {
            is_new: false,
            step: 0,
            name: profile.name.clone(),
            protocol: profile.protocol,
            host: profile.host.clone(),
            port: profile.port.map(|p| p.to_string()).unwrap_or_default(),
            username: profile.username.clone(),
            auth,
            key_path,
            secret: String::new(),
            save_secret: profile.save_secret,
            has_secret,
            forget_secret: false,
            initial_path: profile.initial_path.clone().unwrap_or_default(),
            keepalive: profile.sftp.keepalive_secs.to_string(),
            ftp_security: profile.ftp.security,
            ftp_passive: profile.ftp.passive,
            accept_invalid_certs: profile.ftp.accept_invalid_certs,
            base: profile,
            taken,
            error: None,
            confirm_delete: false,
            first_frame: true,
        }
    }

    fn default_port(&self) -> u16 {
        match (self.protocol, self.ftp_security) {
            (Protocol::Sftp, _) => 22,
            (Protocol::Ftp, FtpSecurity::Implicit) => 990,
            (Protocol::Ftp, _) => 21,
        }
    }

    /// Whether this connection logs in with a secret the form can store.
    fn secret_label(&self) -> Option<&'static str> {
        match (self.protocol, self.auth) {
            (Protocol::Ftp, _) if self.username.trim().is_empty() => None,
            (Protocol::Ftp, _) | (Protocol::Sftp, Auth::Password) => Some("Password"),
            (Protocol::Sftp, Auth::Key) => Some("Key passphrase"),
            (Protocol::Sftp, Auth::Agent | Auth::Interactive) => None,
        }
    }

    /// The profile as entered, or what is wrong with it. `upto` limits the
    /// checks to the wizard steps filled in so far.
    fn build(&self, upto: usize) -> Result<Profile, String> {
        let mut profile = self.base.clone();
        profile.name = self.name.trim().to_owned();
        profile.protocol = self.protocol;
        profile.host = self.host.trim().to_owned();
        profile.username = self.username.trim().to_owned();
        profile.save_secret = self.save_secret;
        profile.ftp.security = self.ftp_security;
        profile.ftp.passive = self.ftp_passive;
        profile.ftp.accept_invalid_certs = self.accept_invalid_certs;

        // Step 0: server.
        if profile.name.is_empty() {
            return Err("Give the folder a name.".into());
        }
        sf_config::validate_folder_name(&profile.name).map_err(|e| capitalize(e.to_string()))?;
        if self
            .taken
            .iter()
            .any(|taken| taken.to_lowercase() == profile.name.to_lowercase())
        {
            return Err(format!(
                "There is already a folder named \"{}\".",
                profile.name
            ));
        }
        if profile.host.is_empty() {
            return Err("Enter the server's address.".into());
        }
        if profile.host.contains("://") {
            return Err("Enter only the server's name, without \"sftp://\" or \"ftp://\".".into());
        }
        profile.port = match self.port.trim() {
            "" => None,
            text => match text.parse::<u16>() {
                Ok(port) if port > 0 => Some(port),
                _ => return Err("The port must be a number between 1 and 65535.".into()),
            },
        };
        if upto == 0 {
            return Ok(profile);
        }

        // Step 1: sign in.
        if self.protocol == Protocol::Sftp && profile.username.is_empty() {
            return Err("Enter the user name to sign in with.".into());
        }
        profile.sftp.auth = match self.auth {
            Auth::Password => SftpAuth::Password,
            Auth::Key => {
                let path = self.key_path.trim().trim_matches('"');
                if self.protocol == Protocol::Sftp {
                    if path.is_empty() {
                        return Err("Choose the private key file.".into());
                    }
                    if !std::path::Path::new(path).is_file() {
                        return Err(format!("The key file \"{path}\" does not exist."));
                    }
                }
                SftpAuth::PublicKey {
                    key_path: PathBuf::from(path),
                }
            }
            Auth::Agent => SftpAuth::Agent,
            Auth::Interactive => SftpAuth::KeyboardInteractive,
        };
        if upto == 1 {
            return Ok(profile);
        }

        // Step 2: options.
        profile.initial_path = match self.initial_path.trim() {
            "" => None,
            path if path.starts_with('/') => Some(path.to_owned()),
            _ => return Err("The folder on the server must start with \"/\".".into()),
        };
        profile.sftp.keepalive_secs = match self.keepalive.trim() {
            "" => 0,
            text => text
                .parse()
                .map_err(|_| "The keepalive interval must be a number of seconds.".to_owned())?,
        };
        profile.validate().map_err(|e| capitalize(e.to_string()))?;
        Ok(profile)
    }

    fn finish(&mut self, done: &mut Option<Response>) {
        match self.build(2) {
            Ok(profile) => {
                let typed = !self.secret.is_empty() && self.secret_label().is_some();
                *done = Some(Response::Connection {
                    profile,
                    secret: typed.then(|| std::mem::take(&mut self.secret)),
                    forget_secret: self.forget_secret && !typed,
                });
            }
            Err(e) => self.error = Some(e),
        }
    }

    fn row(ui: &mut egui::Ui, label: &str, add: impl FnOnce(&mut egui::Ui)) {
        ui.horizontal(|ui| {
            ui.allocate_ui_with_layout(
                egui::vec2(LABEL_WIDTH, 20.0),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.set_min_width(LABEL_WIDTH);
                    ui.label(label);
                },
            );
            add(ui);
        });
        ui.add_space(2.0);
    }

    fn server_section(&mut self, ui: &mut egui::Ui) {
        Self::row(ui, "Folder name", |ui| {
            let field = ui.add(
                egui::TextEdit::singleline(&mut self.name)
                    .hint_text("as shown in the drive")
                    .desired_width(f32::INFINITY),
            );
            if self.first_frame && self.name.is_empty() {
                field.request_focus();
            }
        });
        Self::row(ui, "Protocol", |ui| {
            ui.radio_value(&mut self.protocol, Protocol::Sftp, "SFTP (SSH)");
            ui.radio_value(&mut self.protocol, Protocol::Ftp, "FTP / FTPS");
        });
        Self::row(ui, "Server", |ui| {
            let port_hint = self.default_port().to_string();
            let field = ui.add(
                egui::TextEdit::singleline(&mut self.host)
                    .hint_text("example.com")
                    .desired_width(ui.available_width() - 104.0),
            );
            if self.first_frame && !self.name.is_empty() && self.host.is_empty() {
                field.request_focus();
            }
            ui.label("Port");
            ui.add(
                egui::TextEdit::singleline(&mut self.port)
                    .hint_text(port_hint)
                    .desired_width(f32::INFINITY),
            )
            .on_hover_text("Leave empty for the default");
        });
        if self.protocol == Protocol::Ftp {
            Self::row(ui, "Encryption", |ui| {
                egui::ComboBox::from_id_salt("ftp-security")
                    .width(260.0)
                    .selected_text(security_label(self.ftp_security))
                    .show_ui(ui, |ui| {
                        for option in [
                            FtpSecurity::None,
                            FtpSecurity::Explicit,
                            FtpSecurity::Implicit,
                        ] {
                            ui.selectable_value(
                                &mut self.ftp_security,
                                option,
                                security_label(option),
                            );
                        }
                    });
            });
        }
    }

    fn sign_in_section(&mut self, ui: &mut egui::Ui) {
        let user_hint = if self.protocol == Protocol::Ftp {
            "leave empty for anonymous"
        } else {
            ""
        };
        Self::row(ui, "User name", |ui| {
            let field = ui.add(
                egui::TextEdit::singleline(&mut self.username)
                    .hint_text(user_hint)
                    .desired_width(f32::INFINITY),
            );
            if self.first_frame && self.is_new {
                field.request_focus();
            }
        });
        if self.protocol == Protocol::Sftp {
            Self::row(ui, "Sign in with", |ui| {
                egui::ComboBox::from_id_salt("auth")
                    .width(260.0)
                    .selected_text(self.auth.label())
                    .show_ui(ui, |ui| {
                        for option in [Auth::Password, Auth::Key, Auth::Agent, Auth::Interactive] {
                            ui.selectable_value(&mut self.auth, option, option.label());
                        }
                    });
            });
            if self.auth == Auth::Key {
                Self::row(ui, "Key file", |ui| {
                    if ui.button("Browse...").clicked() {
                        let mut picker = rfd::FileDialog::new().set_title("Private key file");
                        if let Some(home) = std::env::home_dir() {
                            picker = picker.set_directory(home.join(".ssh"));
                        }
                        if let Some(path) = picker.pick_file() {
                            self.key_path = path.display().to_string();
                        }
                    }
                    ui.add(
                        egui::TextEdit::singleline(&mut self.key_path).desired_width(f32::INFINITY),
                    );
                });
            }
        }
        if let Some(label) = self.secret_label() {
            let hint = if self.has_secret && !self.forget_secret {
                "saved - leave empty to keep it"
            } else {
                "leave empty to be asked when connecting"
            };
            Self::row(ui, label, |ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut self.secret)
                        .password(true)
                        .hint_text(hint)
                        .desired_width(f32::INFINITY),
                );
            });
            Self::row(ui, "", |ui| {
                ui.checkbox(&mut self.save_secret, "Remember it in the keychain");
            });
            if self.has_secret {
                Self::row(ui, "", |ui| {
                    ui.checkbox(&mut self.forget_secret, "Forget the saved one");
                });
            }
        } else if self.protocol == Protocol::Sftp && self.auth == Auth::Agent {
            Self::row(ui, "", |ui| {
                ui.weak("Uses the keys loaded in your SSH agent (OpenSSH agent or Pageant).");
            });
        }
    }

    fn options_section(&mut self, ui: &mut egui::Ui) {
        Self::row(ui, "Folder on server", |ui| {
            ui.add(
                egui::TextEdit::singleline(&mut self.initial_path)
                    .hint_text("/path - empty opens your home folder")
                    .desired_width(f32::INFINITY),
            );
        });
        match self.protocol {
            Protocol::Sftp => Self::row(ui, "Keepalive", |ui| {
                ui.add(egui::TextEdit::singleline(&mut self.keepalive).desired_width(48.0));
                ui.label("seconds between keepalives (0 = off)");
            }),
            Protocol::Ftp => {
                Self::row(ui, "", |ui| {
                    ui.checkbox(&mut self.ftp_passive, "Passive mode (recommended)");
                });
                if self.ftp_security != FtpSecurity::None {
                    Self::row(ui, "", |ui| {
                        ui.checkbox(
                            &mut self.accept_invalid_certs,
                            "Accept self-signed or invalid certificates",
                        );
                    });
                }
            }
        }
    }

    fn wizard_ui(&mut self, ui: &mut egui::Ui, done: &mut Option<Response>) {
        ui.horizontal(|ui| {
            ui.heading("New connection");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.weak(format!(
                    "Step {} of {}: {}",
                    self.step + 1,
                    STEPS.len(),
                    STEPS[self.step]
                ));
            });
        });
        ui.separator();
        ui.add_space(6.0);
        match self.step {
            0 => self.server_section(ui),
            1 => self.sign_in_section(ui),
            _ => self.options_section(ui),
        }

        let last = self.step == STEPS.len() - 1;
        let enter = ui.input(|i| i.key_pressed(egui::Key::Enter));
        ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("Cancel").clicked() {
                        *done = Some(Response::Cancelled);
                    }
                    let forward = if last { "Create" } else { "Next >" };
                    if ui.button(forward).clicked() || enter {
                        if last {
                            self.finish(done);
                        } else {
                            match self.build(self.step) {
                                Ok(_) => {
                                    self.step += 1;
                                    self.error = None;
                                    self.first_frame = true; // focus the new step
                                }
                                Err(e) => self.error = Some(e),
                            }
                        }
                    }
                    if self.step > 0 && ui.button("< Back").clicked() {
                        self.step -= 1;
                        self.error = None;
                    }
                });
            });
            if let Some(error) = &self.error {
                ui.colored_label(ui.visuals().error_fg_color, error);
            }
        });
    }

    fn settings_ui(&mut self, ui: &mut egui::Ui, done: &mut Option<Response>) {
        ui.heading(format!("Connection settings: {}", self.base.name));
        ui.separator();

        // The fields come first so that Tab reaches them before the
        // buttons; the space for the button bar is set aside by hand.
        const BAR_HEIGHT: f32 = 64.0;
        egui::ScrollArea::vertical()
            .max_height(ui.available_height() - BAR_HEIGHT)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.add_space(4.0);
                ui.strong(STEPS[0]);
                self.server_section(ui);
                ui.add_space(8.0);
                ui.strong(STEPS[1]);
                self.sign_in_section(ui);
                ui.add_space(8.0);
                ui.strong(STEPS[2]);
                self.options_section(ui);
            });

        ui.separator();
        match &self.error {
            Some(error) => ui.colored_label(ui.visuals().error_fg_color, error),
            None => ui.label(""),
        };
        ui.horizontal(|ui| {
            if self.confirm_delete {
                ui.label("Delete this connection? Files on the server are not touched.");
                if ui.button("Delete").clicked() {
                    *done = Some(Response::DeleteConnection);
                }
                if ui.button("Keep").clicked() {
                    self.confirm_delete = false;
                }
                return;
            }
            // In Tab order: Save, Cancel, and only then Delete.
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let enter = ui.input(|i| i.key_pressed(egui::Key::Enter));
                let cancel = ui.button("Cancel");
                let save = ui.button("Save");
                if save.clicked() || (enter && !cancel.has_focus()) {
                    self.finish(done);
                } else if cancel.clicked() {
                    *done = Some(Response::Cancelled);
                }
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    if ui.button("Delete connection...").clicked() {
                        self.confirm_delete = true;
                    }
                });
            });
        });
    }
}
impl Dialog for Form {
    fn title(&self) -> String {
        if self.is_new {
            "New connection".to_owned()
        } else {
            format!("{} - Connection settings", self.base.name)
        }
    }

    fn size(&self) -> [f32; 2] {
        if self.is_new {
            [520.0, 300.0]
        } else {
            [540.0, 520.0]
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, done: &mut Option<Response>) {
        // Fields take the focus on the first frame and after a step change.
        let focusing = self.first_frame;
        if self.is_new {
            self.wizard_ui(ui, done);
        } else {
            self.settings_ui(ui, done);
        }
        if focusing {
            self.first_frame = false;
        }
    }
}

fn security_label(security: FtpSecurity) -> &'static str {
    match security {
        FtpSecurity::None => "None (plain FTP, not encrypted)",
        FtpSecurity::Explicit => "TLS, explicit (FTPS on the FTP port)",
        FtpSecurity::Implicit => "TLS, implicit (FTPS on port 990)",
    }
}

fn capitalize(text: String) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect::<String>() + ".",
        None => text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn filled() -> Form {
        let mut form = Form::new_connection(Some("Work".into()), vec!["Other".into()]);
        form.host = "example.com".into();
        form.username = "me".into();
        form
    }

    #[test]
    fn builds_a_valid_profile() {
        let mut form = filled();
        form.port = " 2222 ".into();
        form.initial_path = "/srv".into();
        let profile = form.build(2).unwrap();
        assert_eq!(profile.name, "Work");
        assert_eq!(profile.port, Some(2222));
        assert_eq!(profile.initial_path.as_deref(), Some("/srv"));
        assert_eq!(profile.sftp.auth, SftpAuth::Password);
        assert!(profile.validate().is_ok());
    }

    #[test]
    fn steps_check_only_their_own_fields() {
        let mut form = filled();
        form.username.clear();
        assert!(form.build(0).is_ok(), "user name belongs to step 2");
        assert!(form.build(1).is_err());

        form.protocol = Protocol::Ftp;
        assert!(form.build(2).is_ok(), "FTP may be anonymous");
        assert_eq!(form.secret_label(), None);
    }

    #[test]
    fn rejects_bad_input() {
        let mut form = filled();
        form.name = "other".into();
        assert!(form.build(0).is_err(), "name taken, whatever the case");
        form.name = "a/b".into();
        assert!(form.build(0).is_err());
        form.name = "Work".into();

        form.host = "sftp://example.com".into();
        assert!(form.build(0).is_err());
        form.host = "example.com".into();

        form.port = "0".into();
        assert!(form.build(0).is_err());
        form.port = "x".into();
        assert!(form.build(0).is_err());
        form.port.clear();

        form.auth = Auth::Key;
        assert!(form.build(1).is_err(), "no key file chosen");
        form.key_path = "Z:/no/such/key".into();
        assert!(form.build(1).is_err());
        form.auth = Auth::Password;

        form.initial_path = "relative".into();
        assert!(form.build(2).is_err());
    }

    #[test]
    fn editing_keeps_identity() {
        let mut original = Profile::new("Work", Protocol::Ftp, "ftp.example.com");
        original.ftp.security = FtpSecurity::Explicit;
        let mut form = Form::edit(original.clone(), vec![], true);
        form.name = "Renamed".into();
        let edited = form.build(2).unwrap();
        assert_eq!(edited.id, original.id);
        assert_eq!(edited.name, "Renamed");
        assert_eq!(edited.ftp.security, FtpSecurity::Explicit);
    }
}
