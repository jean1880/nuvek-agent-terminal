pub mod contract;
pub mod process;
pub mod replay;
pub mod startup;
pub mod thread;
pub mod translate;

use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};

use tauri::ipc::Channel;
use tauri::State;
use tokio::sync::mpsc::UnboundedSender;
use tracing_subscriber::EnvFilter;

use contract::{ThreadEvent, Verdict};
use thread::{Ask, Source};

/// The window's one thread and where it comes from.
struct Open {
    source: Source,
    ask: Mutex<Option<UnboundedSender<Ask>>>,
}

impl Open {
    /// Passes what the user asked to the thread.
    fn send(&self, ask: Ask) -> Result<(), String> {
        self.ask
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .and_then(|thread| thread.send(ask).ok())
            .ok_or_else(|| "This thread has ended.".to_owned())
    }
}

/// Opens the thread the app was started for, ending the one before it.
#[tauri::command]
fn open_thread(open: State<'_, Open>, events: Channel<ThreadEvent>) -> Result<(), String> {
    let mut ask = open.ask.lock().unwrap_or_else(PoisonError::into_inner);
    *ask = None;
    *ask = Some(thread::open(open.source.clone(), move |event| {
        if let Err(error) = events.send(event) {
            tracing::warn!(%error, "the window did not take an event");
        }
    })?);
    Ok(())
}

/// Sends the user's message.
#[tauri::command]
fn send_message(open: State<'_, Open>, text: String) -> Result<(), String> {
    if text.trim().is_empty() {
        return Err("The message is empty.".to_owned());
    }
    open.send(Ask::Prompt(text))
}

/// Answers an approval.
#[tauri::command]
fn answer_approval(open: State<'_, Open>, request: String, verdict: Verdict) -> Result<(), String> {
    open.send(Ask::Approve { request, verdict })
}

/// Answers a question, by question text.
#[tauri::command]
fn answer_question(
    open: State<'_, Open>,
    request: String,
    answers: BTreeMap<String, String>,
) -> Result<(), String> {
    open.send(Ask::Answer { request, answers })
}

/// Stops the running turn.
#[tauri::command]
fn stop_turn(open: State<'_, Open>) -> Result<(), String> {
    open.send(Ask::Interrupt)
}

/// Runs the app until its window closes.
pub fn run(source: Source) -> tauri::Result<()> {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();
    tauri::Builder::default()
        .manage(Open {
            source,
            ask: Mutex::new(None),
        })
        .invoke_handler(tauri::generate_handler![
            open_thread,
            send_message,
            answer_approval,
            answer_question,
            stop_turn
        ])
        .run(tauri::generate_context!())
}
