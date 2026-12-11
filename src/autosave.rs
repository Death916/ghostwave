//! Periodic session autosave: publishes a [`Message::Autosave`] on a fixed
//! period, independently of the animation tick ([`crate::tick`]).
//!
//! Both periodics ride iced's timer, so neither needs a thread of its own.

use std::time::Duration;

use iced::Subscription;

use crate::Message;

/// How often the session file is written.
const PERIOD: Duration = Duration::from_secs(2);

/// Streams a [`Message::Autosave`] every [`PERIOD`].
pub fn subscription() -> Subscription<Message> {
    iced::time::every(PERIOD).map(|_| Message::Autosave)
}
