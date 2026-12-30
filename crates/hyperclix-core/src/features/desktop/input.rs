//! Direct in-memory pointer, scroll, keyboard, IME text, and resize dispatch for mirrored screens.
use super::Screen;
use anyhow::{Result, ensure};
use hyperclix_proto::messages::mirror::{ScreenCommand, key_input, mouse_input, text_input};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum MouseAction {
    LeftDown = 0,
    LeftUp = 1,
    RightDown = 2,
    RightUp = 3,
    LeftDoubleClick = 4,
    Move = 5,
    WheelForward = 6,
    WheelBackward = 7,
    WheelLeft = 8,
    WheelRight = 9,
}

impl Screen {
    pub async fn resize_app(&self, width: u32, height: u32) -> Result<()> {
        let Some(pkg) = &self.inner.package else {
            return Ok(());
        };
        ensure!(width > 0 && height > 0, "dimensions must be > 0");
        let c = self.config();
        let cmd = ScreenCommand::App {
            package: pkg.clone(),
            width,
            height,
            density: 0,
            screen_id: c.screen_id,
            resize: true,
            prefer_phone_ime: false,
        };
        self.inner.channel.send(&cmd.encode()).await
    }

    pub async fn commit_text(&self, text: &str) -> Result<()> {
        let c = self.config();
        self.inner
            .channel
            .send(&text_input(c.session_id, c.screen_id, text.to_owned()))
            .await
    }

    pub async fn mouse(
        &self,
        action: MouseAction,
        x: i32,
        y: i32,
        state: u32,
        scroll_delta: i32,
    ) -> Result<()> {
        let c = self.config();
        self.inner
            .channel
            .send(&mouse_input(
                c.session_id,
                c.screen_id,
                action as u32,
                state,
                x,
                y,
                scroll_delta,
            ))
            .await
    }

    pub async fn key(&self, code: u32, down: bool, meta: u32) -> Result<()> {
        let c = self.config();
        self.inner
            .channel
            .send(&key_input(c.session_id, c.screen_id, code, meta, down))
            .await
    }
}
