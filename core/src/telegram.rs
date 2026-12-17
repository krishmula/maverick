//! The Telegram bot that lets the user decide postings from their phone.
//!
//! Maverick asks Telegram for new taps itself (long polling), so nothing has to reach the Mac
//! from outside. The bot token lives in the Keychain. The bot answers one chat only: the first
//! one that sends `/start` with the pairing code Connections shows.

use std::time::Duration;

use serde_json::{Value, json};

use jiff::Timestamp;
use rusqlite::{OptionalExtension as _, params};

use crate::credentials::{self, Password};
use crate::http;
use crate::jobs::Decision;
use crate::store::{Store, StoreError};

/// The Keychain item that holds the bot token.
pub const TOKEN_SERVICE: &str = "dev.maverick.telegram";
const TOKEN_ACCOUNT: &str = "bot-token";
/// Moves the bot to another server, which is how tests avoid Telegram.
const API_ENV: &str = "MAVERICK_TELEGRAM_API";
const API: &str = "https://api.telegram.org";
/// How long one request for new taps waits on Telegram before it comes back empty.
pub const WAIT: Duration = Duration::from_secs(50);

pub async fn stored_token() -> Result<Option<Password>, String> {
    credentials::secret(TOKEN_SERVICE, TOKEN_ACCOUNT).await
}

pub async fn save_token(token: &Password) -> Result<(), String> {
    credentials::store(TOKEN_SERVICE, TOKEN_ACCOUNT, token).await
}

pub async fn forget_token() -> Result<(), String> {
    credentials::forget(TOKEN_SERVICE, TOKEN_ACCOUNT).await
}

/// A code the user sends to the bot as `/start <code>` to make their chat the one it answers.
pub fn pairing_code() -> String {
    format!("{:06}", fastrand::u32(0..1_000_000))
}

#[derive(Clone, Debug)]
pub struct Bot {
    token: Password,
    api: String,
}

/// What the user did in the chat.
#[derive(Clone, Debug, PartialEq)]
pub struct Update {
    /// Telegram's number for the update. The next request asks for those after it.
    pub id: i64,
    pub chat: i64,
    pub said: Said,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Said {
    /// A press of a button under a message.
    Tap {
        /// Answered so the phone stops showing the button as busy.
        callback: String,
        data: String,
    },
    Text(String),
}

/// What the user asked for, read from a tap or a message.
#[derive(Clone, Debug, PartialEq)]
pub enum Command {
    /// `/start <code>`: pair this chat.
    Start(String),
    /// Decide the posting with this store id.
    Decide(i64, Decision),
    /// Approve every posting in the queue.
    RunQueue,
    /// Send more pending postings.
    More,
}

impl Command {
    pub fn read(said: &Said) -> Option<Self> {
        match said {
            Said::Tap { data, .. } => {
                let (action, id) = data.split_once(':')?;
                let decision = match action {
                    "a" => Decision::Approved,
                    "q" => Decision::Queued,
                    "s" => Decision::Skipped,
                    _ => return None,
                };
                Some(Self::Decide(id.parse().ok()?, decision))
            }
            Said::Text(text) => {
                let mut words = text.split_whitespace();
                // A command in a group chat can carry the bot's name: `/queue@maverick_bot`.
                let command = words.next()?.split('@').next()?;
                match command {
                    "/start" => Some(Self::Start(words.next().unwrap_or_default().to_owned())),
                    "/queue" => Some(Self::RunQueue),
                    "/more" => Some(Self::More),
                    _ => None,
                }
            }
        }
    }
}

/// One message the bot shows: text and rows of buttons under it.
#[derive(Clone, Debug, PartialEq)]
pub struct Message {
    pub text: String,
    pub buttons: Vec<Vec<Button>>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Button {
    /// Sends `data` back as a tap.
    Tap { label: String, data: String },
    /// Opens a web address.
    Link { label: String, url: String },
}

impl Message {
    /// The fields Telegram reads for a message's text and buttons.
    fn fields(&self) -> Value {
        let rows: Vec<Vec<Value>> = self
            .buttons
            .iter()
            .map(|row| {
                row.iter()
                    .map(|button| match button {
                        Button::Tap { label, data } => json!({"text": label, "callback_data": data}),
                        Button::Link { label, url } => json!({"text": label, "url": url}),
                    })
                    .collect()
            })
            .collect();
        json!({
            "text": self.text,
            "link_preview_options": {"is_disabled": true},
            "reply_markup": {"inline_keyboard": rows},
        })
    }

    /// The message as stored, so Maverick edits it only when what it shows changed.
    pub fn shown(&self) -> String {
        self.fields().to_string()
    }
}

/// Where a posting the bot sent stands.
#[derive(Clone, Debug, PartialEq)]
pub enum PostingState {
    /// Waits on the user's decision.
    Pending,
    /// Set aside for the queue.
    Queued,
    Skipped,
    /// Approved, with one sentence on where Maverick is with it, such as `Filling the form.`
    Approved(String),
    /// Maverick could not apply. The text says why.
    Error(String),
    Applied,
}

/// What the message about one posting says.
#[derive(Clone, Debug, PartialEq)]
pub struct PostingCard {
    /// The posting's store id, which its buttons carry.
    pub id: i64,
    pub title: String,
    pub company: String,
    pub location: Option<String>,
    pub score: Option<u8>,
    pub apply_ready: bool,
    /// Where it can be read, such as the posting's page.
    pub address: String,
    pub state: PostingState,
}

impl PostingCard {
    pub fn message(&self) -> Message {
        let mut text = format!("{} at {}", self.title, self.company);
        let facts: Vec<String> = [
            self.score.map(|score| format!("score {score}")),
            self.apply_ready.then(|| "apply-ready".to_owned()),
            self.location.clone().filter(|place| !place.is_empty()),
        ]
        .into_iter()
        .flatten()
        .collect();
        if !facts.is_empty() {
            text.push('\n');
            text.push_str(&facts.join(" · "));
        }
        let status = match &self.state {
            PostingState::Pending => None,
            PostingState::Queued => Some("In the queue. Send /queue to apply to all of it.".to_owned()),
            PostingState::Skipped => Some("Skipped.".to_owned()),
            PostingState::Approved(status) => Some(format!("Approved. {status}")),
            PostingState::Error(why) => Some(format!("In Errors: {why}")),
            PostingState::Applied => Some("Applied.".to_owned()),
        };
        if let Some(status) = status {
            text.push_str("\n\n");
            text.push_str(&status);
        }
        let tap = |label: &str, action: &str| Button::Tap {
            label: label.to_owned(),
            data: format!("{action}:{}", self.id),
        };
        let mut buttons = match &self.state {
            PostingState::Pending => vec![vec![tap("Approve", "a"), tap("Queue", "q"), tap("Skip", "s")]],
            PostingState::Queued => vec![vec![tap("Approve", "a"), tap("Skip", "s")]],
            PostingState::Skipped => vec![vec![tap("Approve", "a"), tap("Queue", "q")]],
            PostingState::Error(_) => vec![vec![tap("Try again", "a"), tap("Skip", "s")]],
            PostingState::Approved(_) | PostingState::Applied => Vec::new(),
        };
        if self.address.starts_with("https://") {
            buttons.push(vec![Button::Link {
                label: "Open posting".to_owned(),
                url: self.address.clone(),
            }]);
        }
        Message { text, buttons }
    }
}

impl Bot {
    pub fn new(token: Password) -> Self {
        let api = std::env::var(API_ENV).unwrap_or_else(|_| API.to_owned());
        Self::at(token, api)
    }

    /// A bot that talks to the server at `api` in place of Telegram.
    pub fn at(token: Password, api: impl Into<String>) -> Self {
        Self { token, api: api.into() }
    }

    /// The bot's username, which also proves Telegram accepts the token.
    pub async fn name(&self) -> Result<String, String> {
        let me = self.call("getMe", &json!({})).await?;
        me["username"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| "Telegram gave the bot no username".to_owned())
    }

    /// The updates after `after`, waiting up to `wait` for one to arrive, and the id to ask
    /// after next time.
    pub async fn updates(&self, after: i64, wait: Duration) -> Result<(Vec<Update>, i64), String> {
        let body = json!({
            "offset": after + 1,
            "timeout": wait.as_secs(),
            "allowed_updates": ["message", "callback_query"],
        });
        let result = self.call("getUpdates", &body).await?;
        Ok((read_updates(&result), last_id(&result).unwrap_or(after).max(after)))
    }

    /// Sends a message and gives back its id. `reply_to` shows it as a reply to that message.
    pub async fn send(&self, chat: i64, message: &Message, reply_to: Option<i64>) -> Result<i64, String> {
        let mut body = message.fields();
        body["chat_id"] = json!(chat);
        if let Some(id) = reply_to {
            body["reply_parameters"] = json!({"message_id": id, "allow_sending_without_reply": true});
        }
        let sent = self.call("sendMessage", &body).await?;
        sent["message_id"]
            .as_i64()
            .ok_or_else(|| "Telegram gave the message no id".to_owned())
    }

    /// Changes what a message shows. A message that already shows it is left as it is.
    pub async fn edit(&self, chat: i64, id: i64, message: &Message) -> Result<(), String> {
        let mut body = message.fields();
        body["chat_id"] = json!(chat);
        body["message_id"] = json!(id);
        match self.call("editMessageText", &body).await {
            Err(error) if error.contains("message is not modified") => Ok(()),
            // The user deleted it, so no later try can change it.
            Err(error) if error.contains("message to edit not found") => Ok(()),
            done => done.map(drop),
        }
    }

    /// Ends the busy state of a tapped button, showing `text` briefly when it is not empty.
    pub async fn answer(&self, callback: &str, text: &str) -> Result<(), String> {
        let body = json!({"callback_query_id": callback, "text": text});
        self.call("answerCallbackQuery", &body).await.map(drop)
    }

    async fn call(&self, method: &str, body: &Value) -> Result<Value, String> {
        // The token is part of the address. curl reads the address on its input, so it never
        // shows in the list of processes, and errors below never repeat the address.
        let url = format!("{}/bot{}/{method}", self.api, self.token.reveal());
        let config = format!(
            "url = {}\nrequest = \"POST\"\nheader = \"Content-Type: application/json\"\ndata-binary = {}\n",
            http::quoted(&url),
            http::quoted(&body.to_string())
        );
        let (status, reply) = http::curl(&config).await?;
        let reply: Value =
            serde_json::from_str(&reply).map_err(|_| format!("Telegram answered with status {status} and no JSON"))?;
        if reply["ok"] != true {
            let why = reply["description"].as_str().unwrap_or("no reason given");
            return Err(format!("Telegram answered with status {status}: {why}"));
        }
        Ok(reply["result"].clone())
    }
}

/// The updates in a `getUpdates` result. One of a kind the bot does not handle is left out.
fn read_updates(result: &Value) -> Vec<Update> {
    let Some(list) = result.as_array() else {
        return Vec::new();
    };
    list.iter()
        .filter_map(|update| {
            let id = update["update_id"].as_i64()?;
            let tap = &update["callback_query"];
            let (chat, said) = if tap.is_object() {
                let said = Said::Tap {
                    callback: tap["id"].as_str()?.to_owned(),
                    data: tap["data"].as_str().unwrap_or_default().to_owned(),
                };
                (tap["message"]["chat"]["id"].as_i64()?, said)
            } else {
                let message = &update["message"];
                let text = message["text"].as_str().unwrap_or_default().to_owned();
                (message["chat"]["id"].as_i64()?, Said::Text(text))
            };
            Some(Update { id, chat, said })
        })
        .collect()
}

/// The id of the last update in a `getUpdates` result, those the bot does not handle included,
/// so none is asked for again.
fn last_id(result: &Value) -> Option<i64> {
    result
        .as_array()?
        .iter()
        .filter_map(|update| update["update_id"].as_i64())
        .max()
}

/// The chat the bot answers, and the last update Maverick handled.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Pairing {
    pub chat: i64,
    pub last_update: i64,
}

/// A message the bot sent about one posting.
#[derive(Clone, Debug, PartialEq)]
pub struct Sent {
    /// The posting's link.
    pub about: String,
    pub chat: i64,
    pub message: i64,
    /// What the message shows, as `Message::shown` gives it.
    pub shown: String,
}

const POSTING: &str = "posting";

impl Store {
    pub fn telegram_pairing(&self) -> Result<Option<Pairing>, StoreError> {
        self.db
            .query_row("SELECT chat_id, last_update FROM telegram_chat", [], |row| {
                Ok(Pairing {
                    chat: row.get(0)?,
                    last_update: row.get(1)?,
                })
            })
            .optional()
    }

    /// Makes `pairing` the chat the bot answers, in place of any other.
    pub fn pair_telegram(&mut self, pairing: Pairing) -> Result<(), StoreError> {
        let write = self.db.transaction()?;
        write.execute("DELETE FROM telegram_messages", [])?;
        write.execute(
            "INSERT INTO telegram_chat (id, chat_id, last_update) VALUES (1, ?1, ?2)
             ON CONFLICT (id) DO UPDATE SET chat_id = excluded.chat_id, last_update = excluded.last_update",
            params![pairing.chat, pairing.last_update],
        )?;
        write.commit()
    }

    pub fn handled_telegram_update(&mut self, last_update: i64) -> Result<(), StoreError> {
        self.db.execute(
            "UPDATE telegram_chat SET last_update = max(last_update, ?1)",
            [last_update],
        )?;
        Ok(())
    }

    /// Forgets the chat and the messages sent to it.
    pub fn unpair_telegram(&mut self) -> Result<(), StoreError> {
        let write = self.db.transaction()?;
        write.execute("DELETE FROM telegram_messages", [])?;
        write.execute("DELETE FROM telegram_chat", [])?;
        write.commit()
    }

    /// The messages sent about postings, the oldest first.
    pub fn telegram_postings(&self) -> Result<Vec<Sent>, StoreError> {
        let mut select = self.db.prepare(
            "SELECT about, chat_id, message_id, shown FROM telegram_messages WHERE kind = ?1 ORDER BY sent_at",
        )?;
        select
            .query_map([POSTING], |row| {
                Ok(Sent {
                    about: row.get(0)?,
                    chat: row.get(1)?,
                    message: row.get(2)?,
                    shown: row.get(3)?,
                })
            })?
            .collect()
    }

    /// Records a message sent about a posting, or what it shows now.
    pub fn record_telegram_posting(&mut self, sent: &Sent) -> Result<(), StoreError> {
        self.db.execute(
            "INSERT INTO telegram_messages (kind, about, chat_id, message_id, shown, sent_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT (kind, about) DO UPDATE SET chat_id = excluded.chat_id,
                 message_id = excluded.message_id, shown = excluded.shown",
            params![
                POSTING,
                sent.about,
                sent.chat,
                sent.message,
                sent.shown,
                Timestamp::now().to_string()
            ],
        )?;
        Ok(())
    }

    /// The store id of the posting at `link`, which the bot's buttons carry.
    pub fn posting_id(&self, link: &str) -> Result<Option<i64>, StoreError> {
        self.db
            .query_row("SELECT id FROM postings WHERE link = ?1", [link], |row| row.get(0))
            .optional()
    }

    pub fn posting_link(&self, id: i64) -> Result<Option<String>, StoreError> {
        self.db
            .query_row("SELECT link FROM postings WHERE id = ?1", [id], |row| row.get(0))
            .optional()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn card(state: PostingState) -> PostingCard {
        PostingCard {
            id: 7,
            title: "Backend Engineer".to_owned(),
            company: "Example Co".to_owned(),
            location: Some("Remote".to_owned()),
            score: Some(82),
            apply_ready: true,
            address: "https://jobs.example.test/7".to_owned(),
            state,
        }
    }

    fn taps(message: &Message) -> Vec<(&str, &str)> {
        message
            .buttons
            .iter()
            .flatten()
            .filter_map(|button| match button {
                Button::Tap { label, data } => Some((label.as_str(), data.as_str())),
                Button::Link { .. } => None,
            })
            .collect()
    }

    #[test]
    fn a_pending_posting_offers_approve_queue_and_skip_and_a_link() {
        let message = card(PostingState::Pending).message();
        assert_eq!(
            message.text,
            "Backend Engineer at Example Co\nscore 82 · apply-ready · Remote"
        );
        assert_eq!(taps(&message), [("Approve", "a:7"), ("Queue", "q:7"), ("Skip", "s:7")]);
        assert_eq!(
            message.buttons.last().unwrap(),
            &[Button::Link {
                label: "Open posting".to_owned(),
                url: "https://jobs.example.test/7".to_owned()
            }]
        );
    }

    #[test]
    fn an_approved_posting_says_where_it_is_and_offers_no_decision() {
        let message = card(PostingState::Approved("Filling the form.".to_owned())).message();
        assert!(message.text.ends_with("\n\nApproved. Filling the form."));
        assert!(taps(&message).is_empty());
    }

    #[test]
    fn a_posting_in_errors_offers_another_try() {
        let message = card(PostingState::Error("this posting is closed".to_owned())).message();
        assert!(message.text.ends_with("In Errors: this posting is closed"));
        assert_eq!(taps(&message), [("Try again", "a:7"), ("Skip", "s:7")]);
    }

    #[test]
    fn what_a_message_shows_changes_with_its_state() {
        let pending = card(PostingState::Pending).message().shown();
        assert_eq!(pending, card(PostingState::Pending).message().shown());
        assert_ne!(pending, card(PostingState::Skipped).message().shown());
    }

    #[test]
    fn taps_and_commands_are_read_and_anything_else_is_not() {
        let tap = |data: &str| Said::Tap {
            callback: "c".to_owned(),
            data: data.to_owned(),
        };
        let text = |text: &str| Said::Text(text.to_owned());
        assert_eq!(
            Command::read(&tap("a:12")),
            Some(Command::Decide(12, Decision::Approved))
        );
        assert_eq!(Command::read(&tap("q:3")), Some(Command::Decide(3, Decision::Queued)));
        assert_eq!(Command::read(&tap("s:3")), Some(Command::Decide(3, Decision::Skipped)));
        assert_eq!(Command::read(&tap("x:3")), None);
        assert_eq!(Command::read(&tap("a:three")), None);
        assert_eq!(
            Command::read(&text("/start 042917")),
            Some(Command::Start("042917".to_owned()))
        );
        assert_eq!(Command::read(&text("/queue@maverick_bot")), Some(Command::RunQueue));
        assert_eq!(Command::read(&text("/more")), Some(Command::More));
        assert_eq!(Command::read(&text("hello")), None);
    }

    #[test]
    fn updates_are_read_from_telegram_s_json() {
        let result = json!([
            {"update_id": 10, "message": {"message_id": 1, "chat": {"id": 55}, "text": "/start 123456"}},
            {"update_id": 11, "callback_query": {"id": "cb1", "data": "a:7",
                "message": {"message_id": 2, "chat": {"id": 55}}}},
            {"update_id": 12, "edited_message": {"chat": {"id": 55}}},
        ]);
        let updates = read_updates(&result);
        assert_eq!(
            updates,
            [
                Update {
                    id: 10,
                    chat: 55,
                    said: Said::Text("/start 123456".to_owned())
                },
                Update {
                    id: 11,
                    chat: 55,
                    said: Said::Tap {
                        callback: "cb1".to_owned(),
                        data: "a:7".to_owned()
                    }
                },
            ]
        );
        assert_eq!(last_id(&result), Some(12));
        assert_eq!(last_id(&json!([])), None);
    }

    #[test]
    fn pairing_keeps_one_chat_and_a_new_pairing_forgets_the_old_messages() {
        let scratch = tempfile::tempdir().unwrap();
        let mut store = Store::open(&scratch.path().join("maverick.db")).unwrap();
        assert_eq!(store.telegram_pairing().unwrap(), None);
        store
            .pair_telegram(Pairing {
                chat: 55,
                last_update: 10,
            })
            .unwrap();
        let sent = Sent {
            about: "p/1".to_owned(),
            chat: 55,
            message: 3,
            shown: "a".to_owned(),
        };
        store.record_telegram_posting(&sent).unwrap();
        store
            .record_telegram_posting(&Sent {
                shown: "b".to_owned(),
                ..sent.clone()
            })
            .unwrap();
        assert_eq!(store.telegram_postings().unwrap()[0].shown, "b");
        store.handled_telegram_update(12).unwrap();
        store.handled_telegram_update(11).unwrap();
        assert_eq!(store.telegram_pairing().unwrap().unwrap().last_update, 12);
        store
            .pair_telegram(Pairing {
                chat: 66,
                last_update: 20,
            })
            .unwrap();
        assert_eq!(
            store.telegram_pairing().unwrap(),
            Some(Pairing {
                chat: 66,
                last_update: 20
            })
        );
        assert!(store.telegram_postings().unwrap().is_empty());
        store.unpair_telegram().unwrap();
        assert_eq!(store.telegram_pairing().unwrap(), None);
    }
}
