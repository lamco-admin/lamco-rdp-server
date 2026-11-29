//! Cursor rendering strategies
//!
//! This module defines different strategies for cursor handling,
//! each optimized for different scenarios.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use tracing::{debug, warn};

use super::{
    predictor::{CursorPredictor, PredictorConfig},
    wire::WirePointer,
};

/// Cursor rendering mode
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum CursorMode {
    /// Client-side cursor rendering (lowest latency)
    /// Server sends cursor shape and position metadata.
    #[default]
    Metadata,

    /// Cursor painted into video frames
    /// Works with all clients but has video latency.
    Painted,

    /// Hidden cursor (for touch/pen input)
    Hidden,

    /// Predictive cursor rendering (Premium)
    /// Uses physics-based prediction to compensate for latency.
    Predictive,
}

impl CursorMode {
    /// Get human-readable description
    pub fn description(&self) -> &'static str {
        match self {
            Self::Metadata => "Client-side rendering (lowest latency)",
            Self::Painted => "Painted in video (maximum compatibility)",
            Self::Hidden => "Cursor hidden",
            Self::Predictive => "Predictive rendering (compensates for latency)",
        }
    }

    /// Check if this mode requires server-side cursor compositing
    ///
    /// Predictive rendering is client-side, same as Metadata; it only changes
    /// which position gets sent, not who draws the cursor.
    pub fn requires_compositing(&self) -> bool {
        matches!(self, Self::Painted)
    }
}

impl std::fmt::Display for CursorMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Metadata => write!(f, "Metadata"),
            Self::Painted => write!(f, "Painted"),
            Self::Hidden => write!(f, "Hidden"),
            Self::Predictive => write!(f, "Predictive"),
        }
    }
}

impl std::str::FromStr for CursorMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "metadata" | "client" | "default" => Ok(Self::Metadata),
            "painted" | "embedded" | "composite" => Ok(Self::Painted),
            "hidden" | "none" | "off" => Ok(Self::Hidden),
            "predictive" | "predict" | "physics" => Ok(Self::Predictive),
            _ => Err(format!("Unknown cursor mode: {s}")),
        }
    }
}

/// Configuration for cursor strategy
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CursorStrategyConfig {
    /// Cursor rendering mode
    #[serde(default)]
    pub mode: CursorMode,

    /// Enable automatic mode selection based on latency
    #[serde(default = "default_true")]
    pub auto_mode: bool,

    /// Latency threshold (ms) above which to enable predictive mode
    #[serde(default = "default_latency_threshold")]
    pub predictive_latency_threshold_ms: u32,

    /// Predictor configuration (for predictive mode)
    #[serde(default)]
    pub predictor: PredictorConfig,

    /// Cursor update rate for separate stream (FPS)
    #[serde(default = "default_cursor_fps")]
    pub cursor_update_fps: u32,
}

fn default_true() -> bool {
    true
}
fn default_latency_threshold() -> u32 {
    100
}
fn default_cursor_fps() -> u32 {
    60
}

impl Default for CursorStrategyConfig {
    fn default() -> Self {
        Self {
            mode: CursorMode::Metadata,
            auto_mode: false,
            predictive_latency_threshold_ms: 100,
            predictor: PredictorConfig::default(),
            cursor_update_fps: 60,
        }
    }
}

impl From<&crate::config::types::CursorPredictorConfig> for PredictorConfig {
    fn from(cfg: &crate::config::types::CursorPredictorConfig) -> Self {
        Self {
            history_size: cfg.history_size,
            lookahead_ms: cfg.lookahead_ms,
            velocity_smoothing: cfg.velocity_smoothing,
            acceleration_smoothing: cfg.acceleration_smoothing,
            max_prediction_distance: cfg.max_prediction_distance,
            min_velocity_threshold: cfg.min_velocity_threshold,
            stop_convergence_rate: cfg.stop_convergence_rate,
        }
    }
}

impl From<&crate::config::types::CursorConfig> for CursorStrategyConfig {
    fn from(cfg: &crate::config::types::CursorConfig) -> Self {
        let mode = cfg.mode.parse().unwrap_or_else(|e| {
            warn!(
                "Invalid cursor.mode {:?} in config, falling back to Metadata: {e}",
                cfg.mode
            );
            CursorMode::Metadata
        });
        Self {
            mode,
            auto_mode: cfg.auto_mode,
            predictive_latency_threshold_ms: cfg.predictive_latency_threshold_ms,
            predictor: (&cfg.predictor).into(),
            cursor_update_fps: cfg.cursor_update_fps,
        }
    }
}

/// Cursor strategy manager
///
/// Manages cursor rendering mode and handles automatic
/// mode switching based on measured latency.
pub struct CursorStrategy {
    /// Configuration
    config: CursorStrategyConfig,

    /// Current active mode
    active_mode: CursorMode,

    /// Cursor predictor (for predictive mode)
    predictor: Option<CursorPredictor>,

    /// Measured network latency (ms)
    measured_latency_ms: u32,

    /// Current cursor position
    current_position: (i32, i32),

    /// Whether `current_position` came from the compositor rather than the
    /// (0, 0) it starts at.
    position_known: bool,

    /// Current cursor shape (for metadata mode)
    current_shape: Option<CursorShape>,

    /// Round-robin cache of the shapes sent to this client, keyed by
    /// content (`shape_key`). Not by the compositor's `CursorMeta::id`:
    /// KWin reports every shape under id 1.
    shape_cache: CursorShapeCache,

    /// Slots of this client's pointer cache the shape cache uses.
    shape_cache_capacity: usize,

    /// Key of the shape the client is showing, if it has been sent one.
    shown_shape: Option<u64>,

    /// The last shape the compositor sent, with its key. Compositors attach a
    /// bitmap only when the shape changes, so a client that shows another
    /// shape or none (a new client, one whose pointer was hidden, one that
    /// missed the frame the bitmap came on) is sent this one.
    last_pointer: Option<(u64, WirePointer)>,

    /// Whether the compositor's latest shape is an invisible one (a bitmap
    /// with no image data). Frames without a bitmap keep it until a shape
    /// with pixels comes.
    shape_invisible: bool,

    /// Streams whose latest cursor metadata put the pointer on them. Mutter,
    /// KWin and the COSMIC portal mark every stream the pointer isn't on, so
    /// it has left what the client sees only once no stream has it.
    pointer_streams: HashSet<u32>,

    /// Counts reports of the pointer on a stream, so a hide waiting out an
    /// earlier absence can tell the pointer came back meanwhile.
    pointer_reports: u64,

    /// Whether a hide is already waiting out the current absence.
    absence_pending: bool,

    /// Whether the client was sent the login screen's arrow and has not had
    /// the desktop's pointer since.
    login_pointer_shown: bool,

    /// Whether a `HidePointer` update has already been sent for the current
    /// hidden/no-cursor span, so it's sent exactly once per transition.
    hidden_sent: bool,

    /// Last position sent to the client as a `PointerPosition` update.
    last_sent_position: Option<(u16, u16)>,
}

/// Pointer-cache slots used until a client's `pointerCacheSize` is known.
const DEFAULT_SHAPE_CACHE_CAPACITY: usize = 8;

/// Most pointer-cache slots used, whatever a client offers. `pointerCacheSize`
/// (MS-RDPBCGR 2.2.7.1.5) is a client-chosen `u16`; mstsc sends 21 and FreeRDP
/// 128, and no desktop cycles through more shapes than this.
const MAX_SHAPE_CACHE_CAPACITY: u16 = 256;

/// Round-robin cache of recently-sent cursor shapes, keyed by `shape_key`.
#[derive(Debug)]
struct CursorShapeCache {
    slots: Vec<Option<u64>>,
    next_evict: usize,
}

impl CursorShapeCache {
    fn new(capacity: usize) -> Self {
        Self {
            slots: vec![None; capacity.max(1)],
            next_evict: 0,
        }
    }

    /// Non-mutating lookup: `Some(index)` if `id` is currently cached.
    fn lookup(&self, id: u64) -> Option<u16> {
        self.slots
            .iter()
            .position(|slot| *slot == Some(id))
            .map(|idx| idx as u16)
    }

    /// Claim a cache slot for `id`, evicting the oldest entry if full.
    /// Callers must only call this once they're actually about to send the
    /// full shape at the returned index — inserting speculatively (e.g.
    /// before confirming a shape was successfully encoded) would leave the
    /// cache claiming a slot the client was never actually sent, so a later
    /// `Hit` on that id would reference nothing real.
    fn insert(&mut self, id: u64) -> u16 {
        let idx = self.next_evict;
        self.slots[idx] = Some(id);
        self.next_evict = (self.next_evict + 1) % self.slots.len();
        idx as u16
    }
}

/// What a frame's cursor shape needs sent (`CursorStrategy::resolve_shape`).
#[derive(Debug, PartialEq)]
pub enum ShapeUpdate {
    /// The client already shows this shape.
    Unchanged,
    /// The client holds this shape in the given pointer cache slot.
    Cached(u16),
    /// Send the shape, to be cached in the given slot.
    New {
        pointer: WirePointer,
        cache_index: u16,
    },
}

/// Identity of a shape by what it looks like.
fn shape_key(pointer: &WirePointer) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    pointer.hash(&mut hasher);
    hasher.finish()
}

/// Cursor shape information
#[derive(Debug, Clone)]
pub struct CursorShape {
    /// Width in pixels
    pub width: u32,
    /// Height in pixels
    pub height: u32,
    /// Hotspot X offset
    pub hotspot_x: u32,
    /// Hotspot Y offset
    pub hotspot_y: u32,
    /// Pixel data (RGBA)
    pub data: Vec<u8>,
}

impl CursorStrategy {
    pub fn new(config: CursorStrategyConfig) -> Self {
        let predictor = if config.mode == CursorMode::Predictive {
            Some(CursorPredictor::new(config.predictor.clone()))
        } else {
            None
        };

        Self {
            active_mode: config.mode,
            predictor,
            measured_latency_ms: 0,
            current_position: (0, 0),
            position_known: false,
            current_shape: None,
            shape_cache: CursorShapeCache::new(DEFAULT_SHAPE_CACHE_CAPACITY),
            shape_cache_capacity: DEFAULT_SHAPE_CACHE_CAPACITY,
            shown_shape: None,
            last_pointer: None,
            shape_invisible: false,
            pointer_streams: HashSet::new(),
            pointer_reports: 0,
            absence_pending: false,
            login_pointer_shown: false,
            hidden_sent: false,
            last_sent_position: None,
            config,
        }
    }

    /// Decide what this frame's cursor shape needs sent. `bitmap` is the
    /// shape converted from this frame's cursor bitmap, if the compositor
    /// attached one (it does only on a change). Returns nothing when the
    /// client already shows the shape.
    pub fn resolve_shape(&mut self, bitmap: Option<WirePointer>) -> ShapeUpdate {
        if let Some(pointer) = bitmap {
            self.remember_shape(pointer);
        }
        let Some((key, pointer)) = &self.last_pointer else {
            return ShapeUpdate::Unchanged;
        };
        let key = *key;
        if self.shown_shape == Some(key) {
            return ShapeUpdate::Unchanged;
        }
        let pointer = pointer.clone();
        self.shown_shape = Some(key);
        if let Some(cache_index) = self.shape_cache.lookup(key) {
            return ShapeUpdate::Cached(cache_index);
        }
        let cache_index = self.shape_cache.insert(key);
        ShapeUpdate::New {
            pointer,
            cache_index,
        }
    }

    /// Keep a shape the compositor sent on a frame that never reaches
    /// `resolve_shape` (one taken before a client connects, a corrupted one,
    /// one the pacer drops), so the next cursor update sends it.
    pub fn remember_shape(&mut self, pointer: WirePointer) {
        self.last_pointer = Some((shape_key(&pointer), pointer));
        self.shape_invisible = false;
    }

    /// The compositor's shape is now an invisible one. The client is shown
    /// nothing until a shape with pixels comes, and a new client isn't sent
    /// the old shape meanwhile.
    pub fn remember_invisible_shape(&mut self) {
        self.last_pointer = None;
        self.shape_invisible = true;
    }

    /// Whether the compositor's latest shape is an invisible one.
    pub fn shape_invisible(&self) -> bool {
        self.shape_invisible
    }

    /// The pointer is on `stream`, per that stream's latest cursor metadata.
    pub fn pointer_on_stream(&mut self, stream: u32) {
        self.pointer_streams.insert(stream);
        self.pointer_reports += 1;
        self.absence_pending = false;
    }

    /// `stream` reports the pointer isn't on it. When that leaves no stream
    /// with the pointer, returns the absence for the caller to wait out
    /// before hiding it (once per absence): the pointer may only be crossing
    /// to another stream, whose report can land just after this one.
    pub fn pointer_off_stream(&mut self, stream: u32) -> Option<u64> {
        self.pointer_streams.remove(&stream);
        if !self.pointer_streams.is_empty() || self.absence_pending {
            return None;
        }
        self.absence_pending = true;
        Some(self.pointer_reports)
    }

    /// Whether the absence `pointer_off_stream` returned still holds: no
    /// stream has reported the pointer since.
    pub fn absence_holds(&self, absence: u64) -> bool {
        self.absence_pending && self.pointer_reports == absence
    }

    /// The pointer for the login screen, which withholds the desktop's: an
    /// arrow, sent once per connection. Clients that draw nothing for the
    /// default pointer, the Android RD Client among them, otherwise show no
    /// cursor to aim at the form with.
    pub fn login_pointer(&mut self) -> ShapeUpdate {
        if self.login_pointer_shown {
            return ShapeUpdate::Unchanged;
        }
        self.login_pointer_shown = true;
        let pointer = super::wire::login_arrow();
        let key = shape_key(&pointer);
        self.shown_shape = Some(key);
        if let Some(cache_index) = self.shape_cache.lookup(key) {
            return ShapeUpdate::Cached(cache_index);
        }
        let cache_index = self.shape_cache.insert(key);
        ShapeUpdate::New {
            pointer,
            cache_index,
        }
    }

    /// The login screen gave way to the desktop: the next cursor frame sends
    /// the desktop's own shape in place of the arrow.
    pub fn leave_login(&mut self) {
        if std::mem::take(&mut self.login_pointer_shown) {
            self.shown_shape = None;
        }
    }

    /// A shape update from `resolve_shape` did not reach the client: forget
    /// what it holds, so nothing refers to a slot it may never have filled.
    pub fn shape_send_failed(&mut self) {
        self.shape_cache = CursorShapeCache::new(self.shape_cache_capacity);
        self.shown_shape = None;
    }

    /// Forget every shape sent to the previous client. A new connection
    /// starts with an empty client pointer cache, so an index cached during
    /// the last session would reference a slot the new client never filled
    /// (xfreerdp3 drops the connection on such a Cached Pointer Update).
    /// `pointer_cache_size` is the client's own, which also bounds the slots:
    /// IronRDP drops a pointer update whose slot is past it.
    pub fn reset_for_new_client(&mut self, pointer_cache_size: u16) {
        self.shape_cache_capacity = usize::from(pointer_cache_size.min(MAX_SHAPE_CACHE_CAPACITY));
        self.shape_cache = CursorShapeCache::new(self.shape_cache_capacity);
        self.shown_shape = None;
        self.login_pointer_shown = false;
        self.hidden_sent = false;
        self.last_sent_position = None;
        // Each stream says again where the pointer is, and an absence the
        // previous client waited out is waited out afresh for this one.
        self.pointer_streams.clear();
        self.pointer_reports += 1;
        self.absence_pending = false;
    }

    /// Whether `position` differs from the last one sent; records it if so.
    /// The compositor reports the cursor on every frame, moved or not, and
    /// each unchanged repeat would still snap a client-drawn cursor.
    pub fn position_changed(&mut self, position: (u16, u16)) -> bool {
        if self.last_sent_position == Some(position) {
            return false;
        }
        self.last_sent_position = Some(position);
        true
    }

    /// Whether a `HidePointer` update still needs to be sent for the
    /// current hidden/no-cursor span. Marks it sent so callers only send it
    /// once; `note_visible` clears the flag on the next real shape/position.
    pub fn needs_hide_update(&mut self) -> bool {
        if self.hidden_sent {
            false
        } else {
            self.hidden_sent = true;
            // A hidden pointer comes back only with a shape update.
            self.shown_shape = None;
            true
        }
    }

    /// Clear the hidden/no-cursor tracking after sending a real update.
    pub fn note_visible(&mut self) {
        self.hidden_sent = false;
    }

    /// Update cursor position
    pub fn update_position(&mut self, x: i32, y: i32) {
        self.current_position = (x, y);
        self.position_known = true;

        if let Some(ref mut predictor) = self.predictor {
            predictor.update(x, y);
        }
    }

    /// Update cursor shape
    pub fn update_shape(&mut self, shape: CursorShape) {
        self.current_shape = Some(shape);
    }

    /// Update measured network latency
    pub fn update_latency(&mut self, latency_ms: u32) {
        self.measured_latency_ms = latency_ms;

        // Auto-switch mode if enabled
        if self.config.auto_mode {
            self.auto_select_mode();
        }

        // Update predictor lookahead based on latency
        if let Some(ref mut predictor) = self.predictor {
            // Use 50-100% of measured latency as lookahead
            let lookahead = (latency_ms as f32 * 0.75).clamp(20.0, 150.0);
            predictor.set_lookahead(lookahead);
        }
    }

    /// Get cursor position to render
    ///
    /// Returns predicted position if in predictive mode,
    /// otherwise returns actual position.
    pub fn render_position(&mut self) -> (i32, i32) {
        match self.active_mode {
            CursorMode::Predictive => {
                if let Some(ref mut predictor) = self.predictor {
                    predictor.get_predicted_position()
                } else {
                    self.current_position
                }
            }
            _ => self.current_position,
        }
    }

    /// Get actual cursor position
    pub fn actual_position(&self) -> (i32, i32) {
        self.current_position
    }

    /// Whether the compositor has reported where the cursor is yet.
    pub fn position_known(&self) -> bool {
        self.position_known
    }

    /// Get current cursor shape
    pub fn shape(&self) -> Option<&CursorShape> {
        self.current_shape.as_ref()
    }

    /// Get active cursor mode
    pub fn mode(&self) -> CursorMode {
        self.active_mode
    }

    /// Set cursor mode explicitly
    pub fn set_mode(&mut self, mode: CursorMode) {
        if mode != self.active_mode {
            debug!("Cursor mode changed: {:?} -> {:?}", self.active_mode, mode);
            self.active_mode = mode;

            // Create or destroy predictor as needed
            match mode {
                CursorMode::Predictive => {
                    if self.predictor.is_none() {
                        // Seeded with where the cursor is: an empty predictor
                        // predicts (0, 0), which went to the client and threw
                        // its cursor into the corner on every switch.
                        let mut predictor = CursorPredictor::new(self.config.predictor.clone());
                        if self.position_known {
                            let (x, y) = self.current_position;
                            predictor.update(x, y);
                        }
                        self.predictor = Some(predictor);
                    }
                }
                _ => {
                    self.predictor = None;
                }
            }
        }
    }

    /// Painted was asked for but the capture can't draw the pointer: send it as metadata for the
    /// rest of the run, and keep the latency switch from bringing painted back. True the first
    /// time.
    pub fn fall_back_from_painted(&mut self) -> bool {
        if self.config.mode != CursorMode::Painted {
            return false;
        }
        self.config.mode = CursorMode::Metadata;
        if self.active_mode == CursorMode::Painted {
            self.set_mode(CursorMode::Metadata);
        }
        true
    }

    /// Get measured latency
    pub fn latency(&self) -> u32 {
        self.measured_latency_ms
    }

    /// Configured cursor update rate (Hz) for the periodic prediction
    /// re-emission loop.
    pub fn update_fps(&self) -> u32 {
        self.config.cursor_update_fps
    }

    /// Check if cursor compositing is needed
    pub fn needs_compositing(&self) -> bool {
        self.active_mode.requires_compositing()
    }

    /// Get cursor predictor (if in predictive mode)
    pub fn predictor(&self) -> Option<&CursorPredictor> {
        self.predictor.as_ref()
    }

    fn auto_select_mode(&mut self) {
        let should_predict = self.measured_latency_ms > self.config.predictive_latency_threshold_ms;

        let new_mode = if should_predict {
            CursorMode::Predictive
        } else {
            self.config.mode // Fall back to configured default
        };

        if new_mode != self.active_mode {
            debug!(
                "Auto-switching cursor mode: {:?} -> {:?} (latency={}ms)",
                self.active_mode, new_mode, self.measured_latency_ms
            );
            self.set_mode(new_mode);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_POINTER_CACHE_SIZE: u16 = 21;

    #[test]
    fn painted_falls_back_to_metadata_once_and_stays_there() {
        let mut strategy = CursorStrategy::new(CursorStrategyConfig {
            mode: CursorMode::Painted,
            auto_mode: true,
            ..CursorStrategyConfig::default()
        });
        assert_eq!(strategy.mode(), CursorMode::Painted);
        assert!(strategy.fall_back_from_painted());
        assert_eq!(strategy.mode(), CursorMode::Metadata);
        assert!(!strategy.fall_back_from_painted());
        // Low latency returns auto mode to the configured mode, which is now metadata.
        strategy.update_latency(10);
        assert_eq!(strategy.mode(), CursorMode::Metadata);
    }

    #[test]
    fn the_shape_cache_uses_the_slots_the_client_offers() {
        let mut strategy = CursorStrategy::new(CursorStrategyConfig::default());
        strategy.reset_for_new_client(2);
        assert_eq!(new_index(strategy.resolve_shape(Some(pointer(0, 1)))), 0);
        assert_eq!(new_index(strategy.resolve_shape(Some(pointer(0, 2)))), 1);
        // Past the client's two slots the oldest goes, instead of a slot IronRDP would drop.
        assert_eq!(new_index(strategy.resolve_shape(Some(pointer(0, 3)))), 0);

        // More than the default of 8 when the client has them.
        strategy.reset_for_new_client(128);
        for fill in 0..100u8 {
            assert_eq!(
                new_index(strategy.resolve_shape(Some(pointer(0, fill)))),
                u16::from(fill)
            );
        }
    }

    #[test]
    fn a_client_without_a_pointer_cache_or_with_a_huge_one_is_bounded() {
        let mut strategy = CursorStrategy::new(CursorStrategyConfig::default());
        strategy.reset_for_new_client(0);
        assert_eq!(new_index(strategy.resolve_shape(Some(pointer(0, 1)))), 0);
        assert_eq!(new_index(strategy.resolve_shape(Some(pointer(0, 2)))), 0);

        strategy.reset_for_new_client(u16::MAX);
        assert_eq!(
            strategy.shape_cache_capacity,
            usize::from(MAX_SHAPE_CACHE_CAPACITY)
        );
    }

    #[test]
    fn test_cursor_mode_from_str() {
        assert_eq!(
            "metadata".parse::<CursorMode>().unwrap(),
            CursorMode::Metadata
        );
        assert_eq!(
            "predictive".parse::<CursorMode>().unwrap(),
            CursorMode::Predictive
        );
        assert_eq!("hidden".parse::<CursorMode>().unwrap(), CursorMode::Hidden);
    }

    #[test]
    fn test_default_config() {
        let config = CursorStrategyConfig::default();
        assert_eq!(config.mode, CursorMode::Metadata);
        assert!(!config.auto_mode);
        assert_eq!(config.predictive_latency_threshold_ms, 100);
    }

    #[test]
    fn test_auto_mode_switching() {
        let mut config = CursorStrategyConfig::default();
        config.auto_mode = true;
        config.predictive_latency_threshold_ms = 100;

        let mut strategy = CursorStrategy::new(config);

        // Low latency - should stay in metadata mode
        strategy.update_latency(50);
        assert_eq!(strategy.mode(), CursorMode::Metadata);

        // High latency - should switch to predictive
        strategy.update_latency(150);
        assert_eq!(strategy.mode(), CursorMode::Predictive);

        // Low latency again - should switch back
        strategy.update_latency(50);
        assert_eq!(strategy.mode(), CursorMode::Metadata);
    }

    #[test]
    fn switching_to_predictive_keeps_the_cursor_where_it_is() {
        let mut config = CursorStrategyConfig::default();
        config.auto_mode = true;
        let mut strategy = CursorStrategy::new(config);
        strategy.update_position(640, 400);

        strategy.update_latency(150);
        assert_eq!(strategy.mode(), CursorMode::Predictive);
        assert_eq!(strategy.render_position(), (640, 400));
    }

    #[test]
    fn test_predictive_mode_creates_predictor() {
        let mut config = CursorStrategyConfig::default();
        config.mode = CursorMode::Predictive;

        let strategy = CursorStrategy::new(config);
        assert!(strategy.predictor().is_some());
    }

    #[test]
    fn test_compositing_required() {
        assert!(!CursorMode::Metadata.requires_compositing());
        assert!(CursorMode::Painted.requires_compositing());
        assert!(!CursorMode::Predictive.requires_compositing());
        assert!(!CursorMode::Hidden.requires_compositing());
    }

    fn pointer(hot_x: u16, fill: u8) -> WirePointer {
        WirePointer {
            width: 2,
            height: 2,
            hot_x,
            hot_y: 0,
            data: vec![fill; 2 * 2 * 4],
        }
    }

    fn new_index(update: ShapeUpdate) -> u16 {
        match update {
            ShapeUpdate::New { cache_index, .. } => cache_index,
            other => panic!("expected a new shape, got {other:?}"),
        }
    }

    #[test]
    fn a_changed_shape_is_sent_whatever_id_the_compositor_gives_it() {
        // KWin reports every shape under the same id; each bitmap it
        // attaches is a new shape all the same.
        let mut strategy = CursorStrategy::new(CursorStrategyConfig::default());
        let arrow = new_index(strategy.resolve_shape(Some(pointer(0, 1))));
        let beam = new_index(strategy.resolve_shape(Some(pointer(1, 2))));
        assert_ne!(arrow, beam);
    }

    #[test]
    fn a_shape_the_client_shows_is_not_sent_again() {
        let mut strategy = CursorStrategy::new(CursorStrategyConfig::default());
        new_index(strategy.resolve_shape(Some(pointer(0, 1))));
        assert_eq!(strategy.resolve_shape(None), ShapeUpdate::Unchanged);
        assert_eq!(
            strategy.resolve_shape(Some(pointer(0, 1))),
            ShapeUpdate::Unchanged
        );
    }

    #[test]
    fn a_recurring_shape_comes_from_the_cache() {
        let mut strategy = CursorStrategy::new(CursorStrategyConfig::default());
        let arrow = new_index(strategy.resolve_shape(Some(pointer(0, 1))));
        new_index(strategy.resolve_shape(Some(pointer(1, 2))));
        assert_eq!(
            strategy.resolve_shape(Some(pointer(0, 1))),
            ShapeUpdate::Cached(arrow)
        );
    }

    #[test]
    fn the_cache_evicts_its_oldest_shape_when_full() {
        let mut strategy = CursorStrategy::new(CursorStrategyConfig::default());
        for fill in 0..DEFAULT_SHAPE_CACHE_CAPACITY as u8 {
            new_index(strategy.resolve_shape(Some(pointer(0, fill))));
        }
        let slot = new_index(strategy.resolve_shape(Some(pointer(0, 200))));
        assert_eq!(slot, 0);
        // The first shape's slot was reused, so it is sent again.
        new_index(strategy.resolve_shape(Some(pointer(0, 0))));
    }

    #[test]
    fn a_new_client_gets_the_current_shape_without_a_bitmap() {
        let mut strategy = CursorStrategy::new(CursorStrategyConfig::default());
        new_index(strategy.resolve_shape(Some(pointer(0, 1))));
        new_index(strategy.resolve_shape(Some(pointer(1, 2))));
        assert!(strategy.needs_hide_update());

        strategy.reset_for_new_client(TEST_POINTER_CACHE_SIZE);

        // Nothing cached for the previous client is referenced: the shape
        // goes out whole, into the new client's first slot.
        match strategy.resolve_shape(None) {
            ShapeUpdate::New {
                pointer: sent,
                cache_index,
            } => {
                assert_eq!(sent, pointer(1, 2));
                assert_eq!(cache_index, 0);
            }
            other => panic!("expected the current shape, got {other:?}"),
        }
        // A hide already sent to the previous client must be sent again.
        assert!(strategy.needs_hide_update());
    }

    #[test]
    fn a_pointer_shown_again_after_a_hide_gets_its_shape() {
        let mut strategy = CursorStrategy::new(CursorStrategyConfig::default());
        let arrow = new_index(strategy.resolve_shape(Some(pointer(0, 1))));
        assert!(strategy.needs_hide_update());
        strategy.note_visible();
        assert_eq!(strategy.resolve_shape(None), ShapeUpdate::Cached(arrow));
    }

    #[test]
    fn a_shape_kept_before_any_client_reaches_the_first_one() {
        // KWin sends its first shape on the first frame of the stream, which the
        // display loop drops while no client is connected (bug 61).
        let mut strategy = CursorStrategy::new(CursorStrategyConfig::default());
        strategy.remember_shape(pointer(0, 1));
        strategy.reset_for_new_client(TEST_POINTER_CACHE_SIZE);
        match strategy.resolve_shape(None) {
            ShapeUpdate::New {
                pointer: sent,
                cache_index,
            } => {
                assert_eq!(sent, pointer(0, 1));
                assert_eq!(cache_index, 0);
            }
            other => panic!("expected the kept shape, got {other:?}"),
        }
        assert_eq!(strategy.resolve_shape(None), ShapeUpdate::Unchanged);
    }

    #[test]
    fn a_newer_kept_shape_replaces_the_one_shown() {
        let mut strategy = CursorStrategy::new(CursorStrategyConfig::default());
        new_index(strategy.resolve_shape(Some(pointer(0, 1))));
        // The frame with the next shape was paced away, so only its bitmap was kept.
        strategy.remember_shape(pointer(1, 2));
        match strategy.resolve_shape(None) {
            ShapeUpdate::New { pointer: sent, .. } => assert_eq!(sent, pointer(1, 2)),
            other => panic!("expected the newer shape, got {other:?}"),
        }
        assert_eq!(strategy.resolve_shape(None), ShapeUpdate::Unchanged);
    }

    #[test]
    fn the_pointer_is_absent_only_once_no_stream_has_it() {
        let mut strategy = CursorStrategy::new(CursorStrategyConfig::default());
        strategy.pointer_on_stream(0);
        // Crossing to stream 1: whichever report lands first, no absence is waited out.
        strategy.pointer_on_stream(1);
        assert_eq!(strategy.pointer_off_stream(0), None);
        assert_eq!(strategy.pointer_off_stream(0), None);

        // Leaving both for a monitor the client isn't shown.
        let absence = strategy
            .pointer_off_stream(1)
            .expect("no stream has the pointer");
        assert!(strategy.absence_holds(absence));
        // The streams keep reporting the absence; it's waited out once.
        assert_eq!(strategy.pointer_off_stream(0), None);
        assert_eq!(strategy.pointer_off_stream(1), None);
    }

    #[test]
    fn a_pointer_that_comes_back_cancels_the_absence() {
        let mut strategy = CursorStrategy::new(CursorStrategyConfig::default());
        strategy.pointer_on_stream(0);
        let absence = strategy
            .pointer_off_stream(0)
            .expect("no stream has the pointer");
        // Crossing from stream 0 to stream 1, stream 0's report landing first.
        strategy.pointer_on_stream(1);
        assert!(!strategy.absence_holds(absence));

        // A new client waits out an absence afresh.
        let absence = strategy
            .pointer_off_stream(1)
            .expect("no stream has the pointer");
        strategy.reset_for_new_client(TEST_POINTER_CACHE_SIZE);
        assert!(!strategy.absence_holds(absence));
        assert!(strategy.pointer_off_stream(0).is_some());
    }

    #[test]
    fn an_invisible_shape_holds_until_one_with_pixels_comes() {
        let mut strategy = CursorStrategy::new(CursorStrategyConfig::default());
        new_index(strategy.resolve_shape(Some(pointer(0, 1))));
        strategy.remember_invisible_shape();
        assert!(strategy.shape_invisible());
        // A new client isn't sent the shape that went invisible.
        strategy.reset_for_new_client(TEST_POINTER_CACHE_SIZE);
        assert_eq!(strategy.resolve_shape(None), ShapeUpdate::Unchanged);

        assert!(matches!(
            strategy.resolve_shape(Some(pointer(1, 2))),
            ShapeUpdate::New { .. }
        ));
        assert!(!strategy.shape_invisible());
    }

    #[test]
    fn the_login_arrow_goes_once_and_gives_way_to_the_desktop_shape() {
        let mut strategy = CursorStrategy::new(CursorStrategyConfig::default());
        new_index(strategy.resolve_shape(Some(pointer(0, 1))));
        new_index(strategy.login_pointer());
        assert_eq!(strategy.login_pointer(), ShapeUpdate::Unchanged);

        strategy.leave_login();
        // The desktop's shape comes back without the compositor resending it.
        assert!(matches!(
            strategy.resolve_shape(None),
            ShapeUpdate::Cached(_)
        ));
        // A later login screen on a new connection gets the arrow again.
        strategy.reset_for_new_client(TEST_POINTER_CACHE_SIZE);
        new_index(strategy.login_pointer());
    }

    #[test]
    fn nothing_is_sent_before_the_compositor_attaches_a_shape() {
        let mut strategy = CursorStrategy::new(CursorStrategyConfig::default());
        assert_eq!(strategy.resolve_shape(None), ShapeUpdate::Unchanged);
    }

    #[test]
    fn after_a_failed_send_the_shape_goes_out_whole() {
        let mut strategy = CursorStrategy::new(CursorStrategyConfig::default());
        new_index(strategy.resolve_shape(Some(pointer(0, 1))));
        strategy.shape_send_failed();
        new_index(strategy.resolve_shape(Some(pointer(0, 1))));
    }

    #[test]
    fn test_unchanged_position_is_not_sent_twice() {
        let mut strategy = CursorStrategy::new(CursorStrategyConfig::default());
        assert!(strategy.position_changed((10, 20)));
        assert!(!strategy.position_changed((10, 20)));
        assert!(strategy.position_changed((11, 20)));
    }

    #[test]
    fn test_new_client_gets_the_current_position_again() {
        let mut strategy = CursorStrategy::new(CursorStrategyConfig::default());
        assert!(strategy.position_changed((10, 20)));
        strategy.reset_for_new_client(TEST_POINTER_CACHE_SIZE);
        assert!(strategy.position_changed((10, 20)));
    }

    #[test]
    fn test_needs_hide_update_fires_once_per_span() {
        let mut strategy = CursorStrategy::new(CursorStrategyConfig::default());
        assert!(strategy.needs_hide_update());
        assert!(!strategy.needs_hide_update());
        strategy.note_visible();
        assert!(strategy.needs_hide_update());
    }

    #[test]
    fn test_config_conversion_parses_mode_and_carries_predictor_fields() {
        let config = crate::config::types::CursorConfig {
            mode: "predictive".to_string(),
            auto_mode: false,
            predictive_latency_threshold_ms: 42,
            cursor_update_fps: 30,
            predictor: crate::config::types::CursorPredictorConfig {
                history_size: 3,
                lookahead_ms: 10.0,
                velocity_smoothing: 0.1,
                acceleration_smoothing: 0.2,
                max_prediction_distance: 50,
                min_velocity_threshold: 1.0,
                stop_convergence_rate: 0.5,
            },
        };

        let strategy_config: CursorStrategyConfig = (&config).into();
        assert_eq!(strategy_config.mode, CursorMode::Predictive);
        assert!(!strategy_config.auto_mode);
        assert_eq!(strategy_config.predictive_latency_threshold_ms, 42);
        assert_eq!(strategy_config.cursor_update_fps, 30);
        assert_eq!(strategy_config.predictor.history_size, 3);
        assert_eq!(strategy_config.predictor.max_prediction_distance, 50);
    }

    #[test]
    fn test_config_conversion_falls_back_to_metadata_on_invalid_mode() {
        let mut config = crate::config::types::CursorConfig::default();
        config.mode = "not-a-real-mode".to_string();

        let strategy_config: CursorStrategyConfig = (&config).into();
        assert_eq!(strategy_config.mode, CursorMode::Metadata);
    }
}
