//! A session handle for a server that starts before its desktop session.
//!
//! The RDP server, its input handler and the connection hooks are built before the portal's
//! permission dialog is answered, so they hold this handle from the start. It forwards to the
//! real session once [`LateSession::attach`] has given it one. Until then input is dropped (the
//! login gate keeps the client on a notice anyway), the lifecycle is persistent, and there is no
//! capture, clipboard or stream to report.

use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;

use super::strategy::{
    ClipboardComponents, ClipboardSource, CursorMode, PipeWireAccess, RebuiltCapture,
    SessionHandle, SessionLifecyclePolicy, SessionType, StreamInfo,
};
use crate::health::HealthReporter;

#[derive(Default)]
pub struct LateSession {
    inner: parking_lot::RwLock<Option<Arc<dyn SessionHandle>>>,
}

impl LateSession {
    pub fn new() -> Self {
        Self::default()
    }

    /// Give the handle its session; from now on every call goes to it.
    pub fn attach(&self, session: Arc<dyn SessionHandle>) {
        *self.inner.write() = Some(session);
    }

    pub fn get(&self) -> Option<Arc<dyn SessionHandle>> {
        self.inner.read().clone()
    }

    /// Take the session back, as before the first attach: The desktop session is being let go,
    /// and a connection meanwhile must not start input on it.
    pub fn detach(&self) -> Option<Arc<dyn SessionHandle>> {
        self.inner.write().take()
    }

    /// The session, when it takes input: A view-only session has no input path, so input sent
    /// to it is dropped here rather than tried and failed.
    fn input(&self) -> Option<Arc<dyn SessionHandle>> {
        self.get()
            .filter(|session| session.session_type() != SessionType::ScreenCastOnly)
    }
}

#[async_trait]
impl SessionHandle for LateSession {
    fn pipewire_access(&self) -> PipeWireAccess {
        // Read once, by the server, from the real session it attaches; never through this handle.
        self.get().map_or(PipeWireAccess::NodeId(0), |session| {
            session.pipewire_access()
        })
    }

    fn streams(&self) -> Vec<StreamInfo> {
        self.get()
            .map(|session| session.streams())
            .unwrap_or_default()
    }

    async fn update_streams(&self, streams: Vec<StreamInfo>) {
        if let Some(session) = self.get() {
            session.update_streams(streams).await;
        }
    }

    fn session_type(&self) -> SessionType {
        self.get()
            .map_or(SessionType::Pending, |session| session.session_type())
    }

    fn supports_client_resize(&self) -> bool {
        self.get()
            .is_some_and(|session| session.supports_client_resize())
    }

    fn capture_follows_resize_itself(&self) -> bool {
        self.get()
            .is_some_and(|session| session.capture_follows_resize_itself())
    }

    fn can_rebuild_capture(&self) -> bool {
        self.get()
            .is_some_and(|session| session.can_rebuild_capture())
    }

    async fn close_capture(&self) -> Result<()> {
        match self.get() {
            Some(session) => session.close_capture().await,
            None => anyhow::bail!("there is no desktop session yet"),
        }
    }

    async fn reopen_capture(&self) -> Result<RebuiltCapture> {
        match self.get() {
            Some(session) => session.reopen_capture().await,
            None => anyhow::bail!("there is no desktop session yet"),
        }
    }

    fn capture_cursor_mode(&self) -> Option<CursorMode> {
        self.get().and_then(|session| session.capture_cursor_mode())
    }

    fn input_granted(&self) -> Option<bool> {
        self.get().and_then(|session| session.input_granted())
    }

    fn prompt_repaint(&self) {
        if let Some(session) = self.get() {
            session.prompt_repaint();
        }
    }

    async fn notify_keyboard_keycode(&self, keycode: i32, pressed: bool) -> Result<()> {
        match self.input() {
            Some(session) => session.notify_keyboard_keycode(keycode, pressed).await,
            None => Ok(()),
        }
    }

    async fn notify_keyboard_keysym(&self, keysym: u32, pressed: bool) -> Result<()> {
        match self.input() {
            Some(session) => session.notify_keyboard_keysym(keysym, pressed).await,
            None => Ok(()),
        }
    }

    async fn notify_pointer_motion_absolute(&self, stream_id: u32, x: f64, y: f64) -> Result<()> {
        match self.input() {
            Some(session) => {
                session
                    .notify_pointer_motion_absolute(stream_id, x, y)
                    .await
            }
            None => Ok(()),
        }
    }

    async fn notify_pointer_button(&self, button: i32, pressed: bool) -> Result<()> {
        match self.input() {
            Some(session) => session.notify_pointer_button(button, pressed).await,
            None => Ok(()),
        }
    }

    async fn notify_pointer_axis(&self, dx: f64, dy: f64) -> Result<()> {
        match self.input() {
            Some(session) => session.notify_pointer_axis(dx, dy).await,
            None => Ok(()),
        }
    }

    async fn notify_pointer_axis_discrete(&self, dx_120: i32, dy_120: i32) -> Result<()> {
        match self.input() {
            Some(session) => session.notify_pointer_axis_discrete(dx_120, dy_120).await,
            None => Ok(()),
        }
    }

    async fn notify_pointer_motion_relative(&self, dx: f64, dy: f64) -> Result<()> {
        match self.input() {
            Some(session) => session.notify_pointer_motion_relative(dx, dy).await,
            None => Ok(()),
        }
    }

    async fn stage_pointer_motion_relative(&self, dx: f64, dy: f64) -> Result<()> {
        match self.input() {
            Some(session) => session.stage_pointer_motion_relative(dx, dy).await,
            None => Ok(()),
        }
    }

    async fn stage_pointer_button(&self, button: i32, pressed: bool) -> Result<()> {
        match self.input() {
            Some(session) => session.stage_pointer_button(button, pressed).await,
            None => Ok(()),
        }
    }

    async fn stage_pointer_axis(&self, dx: f64, dy: f64) -> Result<()> {
        match self.input() {
            Some(session) => session.stage_pointer_axis(dx, dy).await,
            None => Ok(()),
        }
    }

    async fn stage_pointer_axis_discrete(&self, dx_120: i32, dy_120: i32) -> Result<()> {
        match self.input() {
            Some(session) => session.stage_pointer_axis_discrete(dx_120, dy_120).await,
            None => Ok(()),
        }
    }

    async fn stage_pointer_axis_fractional(&self, dx_120: f64, dy_120: f64) -> Result<()> {
        match self.input() {
            Some(session) => session.stage_pointer_axis_fractional(dx_120, dy_120).await,
            None => Ok(()),
        }
    }

    async fn commit_input_batch(&self) -> Result<()> {
        match self.input() {
            Some(session) => session.commit_input_batch().await,
            None => Ok(()),
        }
    }

    async fn notify_touch_down(&self, stream_id: u32, slot: u32, x: f64, y: f64) -> Result<()> {
        match self.input() {
            Some(session) => session.notify_touch_down(stream_id, slot, x, y).await,
            None => Ok(()),
        }
    }

    async fn notify_touch_motion(&self, stream_id: u32, slot: u32, x: f64, y: f64) -> Result<()> {
        match self.input() {
            Some(session) => session.notify_touch_motion(stream_id, slot, x, y).await,
            None => Ok(()),
        }
    }

    async fn notify_touch_up(&self, slot: u32) -> Result<()> {
        match self.input() {
            Some(session) => session.notify_touch_up(slot).await,
            None => Ok(()),
        }
    }

    fn set_health_reporter(&self, reporter: HealthReporter) {
        if let Some(session) = self.get() {
            session.set_health_reporter(reporter);
        }
    }

    fn stream_active_flag(&self) -> Option<Arc<std::sync::atomic::AtomicBool>> {
        self.get().and_then(|session| session.stream_active_flag())
    }

    /// No session yet means no input can be injected: The input batching task discards what it
    /// has instead.
    fn is_session_valid(&self) -> bool {
        self.get().is_some_and(|session| session.is_session_valid())
    }

    fn set_streams(&self, streams: Vec<StreamInfo>) {
        if let Some(session) = self.get() {
            session.set_streams(streams);
        }
    }

    async fn activate_input(&self) -> Result<()> {
        match self.input() {
            Some(session) => session.activate_input().await,
            None => Ok(()),
        }
    }

    fn lifecycle_policy(&self) -> SessionLifecyclePolicy {
        self.get()
            .map_or(SessionLifecyclePolicy::Persistent, |session| {
                session.lifecycle_policy()
            })
    }

    /// A client that connects before the session exists gets it when it's attached, which
    /// establishes it; there is nothing to establish now.
    async fn establish_for_client(&self) -> Result<(Vec<StreamInfo>, bool)> {
        match self.get() {
            Some(session) => session.establish_for_client().await,
            None => Ok((Vec::new(), false)),
        }
    }

    async fn release_after_client(&self) {
        if let Some(session) = self.get() {
            session.release_after_client().await;
        }
    }

    fn clipboard_source(&self) -> ClipboardSource {
        self.get()
            .map_or(ClipboardSource::None, |session| session.clipboard_source())
    }

    async fn build_clipboard(
        &self,
        portal_fallback: Option<ClipboardComponents>,
    ) -> Option<Arc<dyn crate::clipboard::provider::ClipboardProvider>> {
        match self.get() {
            Some(session) => session.build_clipboard(portal_fallback).await,
            None => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_handle_with_no_session_takes_no_input_and_holds_nothing() {
        let late = LateSession::new();
        assert_eq!(late.session_type(), SessionType::Pending);
        assert!(!late.is_session_valid());
        assert!(late.streams().is_empty());
        assert_eq!(late.lifecycle_policy(), SessionLifecyclePolicy::Persistent);
        assert!(matches!(late.clipboard_source(), ClipboardSource::None));
    }
}
