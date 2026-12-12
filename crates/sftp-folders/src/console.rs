//! Prompts on the terminal the drive was mounted from.

use std::io::{BufRead, Write};

use async_trait::async_trait;
use sf_config::SecretKind;
use sf_remote::{
    HostKeyDecision, HostKeyPrompt, InteractivePrompt, Prompter, SecretAnswer, SecretPrompt,
};

/// Asks on stderr/stdin. Prompts are serialised: two servers connecting at
/// once must not interleave their questions.
#[derive(Default)]
pub struct ConsolePrompter {
    turn: tokio::sync::Mutex<()>,
}

/// Runs blocking terminal I/O off the async threads.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    tokio::task::spawn_blocking(f).await.ok()
}

fn read_line(prompt: &str) -> Option<String> {
    eprint!("{prompt}");
    std::io::stderr().flush().ok()?;
    let mut line = String::new();
    // Zero bytes read means stdin is closed: treat as a cancel.
    match std::io::stdin().lock().read_line(&mut line) {
        Ok(n) if n > 0 => Some(line.trim().to_owned()),
        _ => None,
    }
}

#[async_trait]
impl Prompter for ConsolePrompter {
    async fn secret(&self, prompt: SecretPrompt) -> Option<SecretAnswer> {
        let _turn = self.turn.lock().await;
        blocking(move || {
            if prompt.retry {
                eprintln!("That was not accepted. Try again, or press Enter to cancel.");
            }
            let question = match (&prompt.kind, &prompt.key_path) {
                (SecretKind::Passphrase, Some(key)) => {
                    format!(
                        "[{}] Passphrase for key {}: ",
                        prompt.profile_name,
                        key.display()
                    )
                }
                _ => format!(
                    "[{}] Password for {}@{}: ",
                    prompt.profile_name, prompt.username, prompt.host
                ),
            };
            let secret = rpassword::prompt_password(question).ok()?;
            if secret.is_empty() {
                return None;
            }
            Some(SecretAnswer {
                secret,
                // The profile's "save in keychain" setting decides.
                remember: prompt.can_remember,
            })
        })
        .await
        .flatten()
    }

    async fn host_key(&self, prompt: HostKeyPrompt) -> HostKeyDecision {
        let _turn = self.turn.lock().await;
        blocking(move || {
            eprintln!(
                "The server {}:{} is not known yet.\n  {} key fingerprint: {}",
                prompt.host, prompt.port, prompt.algorithm, prompt.fingerprint
            );
            let answer = read_line("Trust it? [y]es, [o]nce only, [N]o: ").unwrap_or_default();
            match answer.to_ascii_lowercase().as_str() {
                "y" | "yes" => HostKeyDecision::Accept,
                "o" | "once" => HostKeyDecision::AcceptOnce,
                _ => HostKeyDecision::Reject,
            }
        })
        .await
        .unwrap_or(HostKeyDecision::Reject)
    }

    async fn interactive(&self, prompt: InteractivePrompt) -> Option<Vec<String>> {
        let _turn = self.turn.lock().await;
        blocking(move || {
            for line in [&prompt.name, &prompt.instructions] {
                if !line.is_empty() {
                    eprintln!("[{}] {line}", prompt.profile_name);
                }
            }
            prompt
                .questions
                .iter()
                .map(|q| {
                    if q.echo {
                        read_line(&q.text)
                    } else {
                        rpassword::prompt_password(&q.text).ok()
                    }
                })
                .collect()
        })
        .await
        .flatten()
    }
}
