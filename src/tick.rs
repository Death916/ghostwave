//! Periodic animation tick: publishes a [`Message::Tick`] on a fixed period.
//!
//! The subscription is iced's own timer, keyed by the period, so a change of
//! rate re-subscribes at the new one and no thread of ours is involved.

use std::time::Duration;

use iced::Subscription;

use crate::Message;
use crate::app::TickRate;

/// The period `rate` ticks at.
fn period(rate: TickRate) -> Duration {
    match rate {
        TickRate::Fast => Duration::from_millis(16),
        TickRate::Slow => Duration::from_millis(125),
        TickRate::Off => Duration::from_secs(3600),
    }
}

/// Streams a [`Message::Tick`] every period `rate` asks for.
pub fn subscription(rate: TickRate) -> Subscription<Message> {
    iced::time::every(period(rate)).map(|_| Message::Tick)
}
