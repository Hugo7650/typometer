use anyhow::Result;
use std::time::Instant;

#[derive(Clone, Copy)]
pub enum Key {
    Period,
    Backspace,
}

pub trait Keyboard {
    async fn press(&mut self, key: Key) -> Result<Instant>;
}
