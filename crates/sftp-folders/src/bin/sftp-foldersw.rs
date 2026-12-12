//! The same program without a console window, for when it is started by
//! the file manager (context menu) or at login. Errors are shown in a
//! dialog instead of being printed.

#![cfg_attr(windows, windows_subsystem = "windows")]

fn main() {
    if let Err(error) = sftp_folders::run() {
        sf_ui::message("SFTP Folders", &format!("{error:#}"));
        std::process::exit(1);
    }
}
