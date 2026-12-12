//! Connection-time questions answered through dialogs.

use async_trait::async_trait;
use sf_config::SecretKind;
use sf_remote::{
    HostKeyDecision, HostKeyPrompt, InteractivePrompt, Prompter, SecretAnswer, SecretPrompt,
};

use crate::{Question, Request, Response, ask};

/// A [`Prompter`] that shows each question as a dialog window.
#[derive(Debug, Default, Clone, Copy)]
pub struct DialogPrompter;

/// Runs a dialog off the async threads. A dialog that cannot be shown
/// counts as cancelled.
async fn ask_async(request: Request) -> Response {
    match tokio::task::spawn_blocking(move || ask(&request)).await {
        Ok(Ok(response)) => response,
        Ok(Err(e)) => {
            tracing::warn!("could not show a dialog: {e}");
            Response::Cancelled
        }
        Err(_) => Response::Cancelled,
    }
}

#[async_trait]
impl Prompter for DialogPrompter {
    async fn secret(&self, prompt: SecretPrompt) -> Option<SecretAnswer> {
        let subject = match (&prompt.kind, &prompt.key_path) {
            (SecretKind::Passphrase, Some(path)) => format!("the key {}", path.display()),
            _ if prompt.username.is_empty() => prompt.host.clone(),
            _ => format!("{}@{}", prompt.username, prompt.host),
        };
        let request = Request::Secret {
            profile_name: prompt.profile_name,
            what: prompt.kind.as_str().to_owned(),
            subject,
            retry: prompt.retry,
            can_remember: prompt.can_remember,
        };
        match ask_async(request).await {
            Response::Secret { secret, remember } => Some(SecretAnswer { secret, remember }),
            _ => None,
        }
    }

    async fn host_key(&self, prompt: HostKeyPrompt) -> HostKeyDecision {
        let request = Request::HostKey {
            host: prompt.host,
            port: prompt.port,
            algorithm: prompt.algorithm,
            fingerprint: prompt.fingerprint,
        };
        match ask_async(request).await {
            Response::HostKey {
                trust: true,
                remember: true,
            } => HostKeyDecision::Accept,
            Response::HostKey {
                trust: true,
                remember: false,
            } => HostKeyDecision::AcceptOnce,
            _ => HostKeyDecision::Reject,
        }
    }

    async fn interactive(&self, prompt: InteractivePrompt) -> Option<Vec<String>> {
        let expected = prompt.questions.len();
        let request = Request::Interactive {
            profile_name: prompt.profile_name,
            name: prompt.name,
            instructions: prompt.instructions,
            questions: prompt
                .questions
                .into_iter()
                .map(|q| Question {
                    text: q.text,
                    echo: q.echo,
                })
                .collect(),
        };
        match ask_async(request).await {
            Response::Interactive { answers } if answers.len() == expected => Some(answers),
            _ => None,
        }
    }
}
