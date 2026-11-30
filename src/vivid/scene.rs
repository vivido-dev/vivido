//! Owner-scoped Vivid 1.5 surface, track, and retained-scene state.

// Rust guideline compliant 2026-10-07
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

#[cfg(test)]
use vivid_protocol::cbor::Value;
use vivid_protocol::identity::{
    AnchorIdentity, ContextIdentity, NodeIdentity, SessionIdentity, SurfaceIdentity, TrackIdentity,
};
use vivid_protocol::revision::{
    ChannelGeneration, SceneRevision, SurfaceGeneration, SurfaceRevision, TargetGeneration,
    TrackRevision,
};
use vivid_protocol::scene::{Fit, SceneNode};

use crate::vivid::target::{ClipRect, NodePlacement, PresentationTarget};
use vivid_protocol::surface::SurfaceDefinition;
use vivid_protocol::track::{
    AudioGain, KindConfiguration, MILESTONE_BUFFERED_ENDED, MILESTONE_CHANNEL_ACCEPTED,
    MILESTONE_CHANNEL_DETACHED, MILESTONE_CLOCK_STARTED, MILESTONE_EOS_ACCEPTED,
    MILESTONE_OUTPUT_READY, MILESTONE_PRESENTED, MILESTONE_TRACK_LOST, TrackConfiguration,
    TrackMode, TrackState,
};

pub type SurfaceKey = SurfaceIdentity;
pub type TrackKey = TrackIdentity;

pub const SLOT_PRIMARY_VIDEO: u64 = 1;
pub const SLOT_AUDIO: u64 = 2;
pub const SLOT_RASTER: u64 = 3;
pub const SLOT_POSTER: u64 = 4;
pub const ALPHA_STRAIGHT: u64 = 1;
const MAX_RETAINED_POSTER_PIXELS: u64 = 64 * 1024 * 1024;
/// Retained posters are also bounded by count, not only by pixels: a detached session holding many
/// tiny frames would otherwise stay within the pixel budget while growing the render list without
/// limit.
const MAX_RETAINED_POSTERS: usize = 256;

/// The most render items one [`SharedScene::snapshot`] can produce.
///
/// Every live session's visible nodes plus the retained posters of detached ones. The compositor
/// sizes its geometry against this, so it has to be the true ceiling rather than a guess.
pub const MAX_RENDER_ITEMS: usize =
    crate::vivid::MAX_SESSIONS * crate::vivid::MAX_SCENE_NODES + MAX_RETAINED_POSTERS;

// Every session may fill its node contract at once, and every retained poster is another item.
// Raising a contract without raising this would let the compositor be handed more geometry than it
// sized itself for, which is the overflow this constant exists to prevent.
const _: () = assert!(
    MAX_RENDER_ITEMS
        >= crate::vivid::MAX_SESSIONS * crate::vivid::MAX_SCENE_NODES + MAX_RETAINED_POSTERS
);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RasterDamageRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

pub use vivid_sdk::video::RgbaBuffer;

#[derive(Debug, Clone)]
pub struct Frame {
    pub frame_id: u64,
    pub pts_us: i64,
    pub width: u32,
    pub height: u32,
    pub sar_num: u32,
    pub sar_den: u32,
    pub alpha_mode: u64,
    pub rgba: Arc<RgbaBuffer>,
    pub damage: Option<Arc<[RasterDamageRect]>>,
}

// The GPU can finish submitting a selection after the decoder publishes the next frame.
#[derive(Debug, Clone)]
struct PresentationBinding {
    track_instance: Arc<()>,
    surface_revision: SurfaceRevision,
    target_generation: TargetGeneration,
    media_epoch: u32,
}

#[derive(Debug, Clone)]
pub struct RenderItem {
    binding: Option<PresentationBinding>,
    pub track_key: TrackKey,
    pub surface_key: SurfaceKey,
    pub surface_generation: SurfaceGeneration,
    pub channel_generation: ChannelGeneration,
    pub x: i64,
    pub y: i64,
    pub width: i64,
    pub height: i64,
    pub fit: Fit,
    pub linear_sampling: bool,
    pub text_anchored: bool,
    pub text_layer: u64,
    pub z_index: i64,
    pub clip: Option<ClipRect>,
    pub frame: Arc<Frame>,
    pub capture_policy: u64,
}

#[derive(Debug, Clone)]
pub struct RenderSnapshot {
    pub topology_revision: u64,
    pub content_revision: u64,
    pub capture_revision: u64,
    pub items: Arc<Vec<RenderItem>>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SceneOptimizationMetrics {
    pub snapshot_rebuilds: u64,
}

#[derive(Debug, Clone)]
pub struct SurfaceStatus {
    pub identity: SurfaceIdentity,
    pub revision: SurfaceRevision,
    pub generation: SurfaceGeneration,
    pub definition: SurfaceDefinition,
    pub active_slots: BTreeMap<u64, u64>,
    pub lifecycle: u64,
}

#[derive(Debug, Clone)]
pub struct TrackStatus {
    pub identity: TrackIdentity,
    pub configuration: TrackConfiguration,
    pub state: TrackState,
    pub lifecycle: u64,
    pub last_decoded_pts_us: Option<i64>,
    pub last_presented_pts_us: Option<i64>,
    pub last_presentation_id: u64,
    pub last_media_record_sequence: u64,
    pub maximum_channel_bytes: u64,
    pub maximum_channel_records: u64,
    pub metrics: TrackMetrics,
    pub audio_gain: AudioGain,
    pub playback_position_pts_us: Option<i64>,
    pub playback_paused: Option<bool>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TrackMetrics {
    pub decoded_frames: u64,
    pub discarded_late_frames: u64,
    pub latency_keyframe_requests: u64,
    pub audio_rebases: u64,
}

#[derive(Debug, Clone)]
pub struct SceneNodeStatus {
    pub identity: NodeIdentity,
    pub node: SceneNode,
}

pub struct SceneStatus {
    pub session: SessionIdentity,
    pub revision: SceneRevision,
    pub target_generation: TargetGeneration,
    pub nodes: Vec<SceneNodeStatus>,
}

/// Why a composited frame did not advance its track's presentation record.
///
/// The two cases are not equally interesting. A resize replaces the surface mapping and the track
/// under a frame that is already in flight, so a superseded record is the expected outcome of
/// ordinary window movement: the frame really was composited, and the record it would have advanced
/// no longer describes what is on screen. A failure is a presenter anomaly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresentationRejection {
    Superseded(&'static str),
    Failed(&'static str),
}

impl std::fmt::Display for PresentationRejection {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (Self::Superseded(reason) | Self::Failed(reason)) = self;
        formatter.write_str(reason)
    }
}

/// Why a scene commit did not apply.
///
/// The three cases carry different registered error codes and different producer recoveries, so
/// they stay distinguishable instead of collapsing into one opaque state failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommitRejection {
    /// The commit was planned against a target the presentation has already moved past.
    StaleTarget,
    /// The scene-revision precondition no longer holds.
    StaleRevision,
    /// The transaction, or one of the mutations in it, is not applicable.
    Failed(&'static str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrackWaitSatisfied {
    pub revision: TrackRevision,
    pub channel_generation: ChannelGeneration,
    pub observed_value: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackWaitEvaluation {
    Satisfied(TrackWaitSatisfied),
    Pending,
    Lost,
    NotVisible,
    NotFound,
    StaleGeneration,
}

#[derive(Debug, Clone)]
struct Surface {
    definition: SurfaceDefinition,
    revision: SurfaceRevision,
    generation: SurfaceGeneration,
    active_slots: BTreeMap<u64, u64>,
    lifecycle: u64,
}

#[derive(Debug, Clone)]
struct Track {
    instance: Arc<()>,
    configuration: TrackConfiguration,
    state: TrackState,
    lifecycle: u64,
    frame: Option<Arc<Frame>>,
    last_decoded_pts_us: Option<i64>,
    last_presented_pts_us: Option<i64>,
    last_presentation_id: u64,
    last_media_record_sequence: u64,
    maximum_channel_bytes: u64,
    maximum_channel_records: u64,
    playback: Option<PlaybackClock>,
    metrics: TrackMetrics,
    audio_gain: AudioGain,
}

impl Track {
    fn check_pacing_channel(&self, generation: ChannelGeneration) -> Result<(), &'static str> {
        if self.state.channel_generation != generation {
            return Err("stale channel generation");
        }
        if self.state.milestones & MILESTONE_CHANNEL_DETACHED != 0 {
            return Err("track channel is detached");
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy)]
struct PlaybackClock {
    synchronized_pending: bool,
    positioned_paused: bool,
    start_pts_us: i64,
    /// The media epoch this exact start was published for.
    ///
    /// A start PTS only describes the timeline the producer flushed to. A relay forwards PLAY
    /// without the FLUSH that preceded it, so its start can name a position in a timeline this
    /// track has already left; honouring it against a later epoch discards that epoch's output
    /// wholesale and leaves the surface with nothing to show.
    start_media_epoch: u32,
    started_at: Option<Instant>,
    played_before_pause: Duration,
    paused_pts_us: Option<i64>,
    eos: bool,
}

impl PlaybackClock {
    fn started(start_pts_us: i64, start_media_epoch: u32) -> Self {
        Self {
            synchronized_pending: false,
            positioned_paused: false,
            start_pts_us,
            start_media_epoch,
            started_at: Some(Instant::now()),
            played_before_pause: Duration::ZERO,
            paused_pts_us: None,
            eos: false,
        }
    }

    fn current_pts_us(self) -> i64 {
        if let Some(pts) = self.paused_pts_us {
            return pts;
        }
        let elapsed = self
            .started_at
            .map(|started| started.elapsed())
            .unwrap_or_default()
            .saturating_add(self.played_before_pause);
        self.start_pts_us.saturating_add(i64::try_from(elapsed.as_micros()).unwrap_or(i64::MAX))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TextAnchor {
    column: usize,
    line: i32,
    alternate: bool,
}

#[derive(Debug, Clone)]
struct RetainedPoster {
    anchor: AnchorIdentity,
    track_key: TrackIdentity,
    surface_generation: SurfaceGeneration,
    channel_generation: ChannelGeneration,
    x: i64,
    y: i64,
    width: i64,
    height: i64,
    fit: Fit,
    linear_sampling: bool,
    text_layer: u64,
    z_index: i64,
    clip: Option<ClipRect>,
    frame: Arc<Frame>,
    capture_policy: u64,
}

#[derive(Debug, Clone)]
struct SessionScene {
    status_revision: vivid_protocol::session_status::Revision,
    revision: SceneRevision,
    target_generation: TargetGeneration,
    nodes: BTreeMap<NodeIdentity, SceneNode>,
    pending: BTreeMap<(ContextIdentity, u64), Vec<NodeMutation>>,
}

#[derive(Debug, Clone)]
enum NodeMutation {
    Create(SceneNode),
    Update(SceneNode),
    Delete(NodeIdentity),
}

#[derive(Default)]
struct State {
    target_generation: TargetGeneration,
    surfaces: HashMap<SurfaceIdentity, Surface>,
    tracks: HashMap<TrackIdentity, Track>,
    scenes: HashMap<SessionIdentity, SessionScene>,
    anchors: HashMap<AnchorIdentity, TextAnchor>,
    gone_anchors: HashSet<AnchorIdentity>,
    detached_sessions: HashSet<SessionIdentity>,
    retained_posters: Vec<RetainedPoster>,
    alternate_screen: bool,
    topology_revision: u64,
    content_revision: u64,
    capture_revision: u64,
    render_cache: Option<Arc<Vec<RenderItem>>>,
}

/// A short scene-lock lease; never retained across GPU work or native presentation.
pub(super) struct OverlayAdmission<'a> {
    _state: std::sync::MutexGuard<'a, State>,
}

impl State {
    fn overlay_binding(
        &self,
        identity: SurfaceIdentity,
        submission: vivid_protocol::overlay::wire::Submission,
    ) -> Option<TargetGeneration> {
        if submission.address.context_id != identity.context().context_id()
            || submission.address.surface_id != identity.surface_id()
        {
            return None;
        }
        let owner = identity.context().session();
        if self.detached_sessions.contains(&owner) {
            return None;
        }
        let surface = self.surfaces.get(&identity)?;
        if surface.lifecycle != 1
            || surface.generation.get() != submission.address.generation
            || surface.active_slots.get(&vivid_sdk::SLOT_VECTOR) != Some(&submission.track_id)
        {
            return None;
        }
        let track = self.tracks.get(&identity.track(submission.track_id).ok()?)?;
        if track.lifecycle != 1
            || track.state.lost
            || track.state.milestones & (MILESTONE_CHANNEL_ACCEPTED | MILESTONE_CHANNEL_DETACHED)
                != MILESTONE_CHANNEL_ACCEPTED
            || track.state.channel_generation.get() != submission.channel_generation
            || track.state.media_epoch != submission.epoch
        {
            return None;
        }
        Some(self.scenes.get(&owner)?.target_generation)
    }

    fn invalidate_topology(&mut self) {
        self.topology_revision = self.topology_revision.wrapping_add(1);
        self.render_cache = None;
    }

    fn invalidate_capture(&mut self) {
        self.capture_revision = self.capture_revision.wrapping_add(1);
        self.invalidate_topology();
    }

    fn replace_cached_frame(&mut self, identity: TrackIdentity, frame: Arc<Frame>) {
        self.content_revision = self.content_revision.wrapping_add(1);
        let Some(items) = self.render_cache.as_mut() else {
            return;
        };
        for item in Arc::make_mut(items)
            .iter_mut()
            .filter(|item| item.track_key == identity && item.binding.is_some())
        {
            item.frame = frame.clone();
        }
    }
}

struct Inner {
    microphone: super::mic::Microphone,
    overlays: Arc<Mutex<super::overlay::Host>>,
    state: Mutex<State>,
    changed: Condvar,
    target: Arc<dyn PresentationTarget>,
    snapshot_rebuilds: AtomicU64,
}

#[derive(Clone)]
pub struct SharedScene(Arc<Inner>);

impl SharedScene {
    pub(crate) fn microphone(&self) -> &super::mic::Microphone {
        &self.0.microphone
    }

    pub(super) fn accept_uplink_channel(
        &self,
        identity: TrackIdentity,
        generation: ChannelGeneration,
    ) -> Result<(), &'static str> {
        let mut state = self.lock();
        let track = state.tracks.get_mut(&identity).ok_or("track missing")?;
        if track.configuration.direction != vivid_protocol::track::TrackDirection::Uplink
            || track.state.channel_generation != generation
            || track.lifecycle != 1
            || track.state.milestones & vivid_protocol::track::MILESTONE_CHANNEL_ACCEPTED != 0
        {
            return Err("microphone generation already attached or stale");
        }
        track.state.revision =
            track.state.revision.advance().map_err(|_| "track revision exhausted")?;
        track.state.milestones = vivid_protocol::track::MILESTONE_CHANNEL_ACCEPTED;
        Ok(())
    }

    /// Build a scene for one presentation target. The target decides what node geometry means,
    /// so it is fixed for the scene's lifetime exactly as it is for a session (core §1).
    pub fn new(target: Arc<dyn PresentationTarget>) -> Self {
        Self(Arc::new(Inner {
            microphone: super::mic::Microphone::default(),
            overlays: Arc::new(Mutex::new(super::overlay::Host::default())),
            state: Mutex::new(State::default()),
            changed: Condvar::new(),
            target,
            snapshot_rebuilds: AtomicU64::new(0),
        }))
    }

    pub fn target(&self) -> &Arc<dyn PresentationTarget> {
        &self.0.target
    }

    pub(crate) fn overlays(&self) -> &Arc<Mutex<super::overlay::Host>> {
        &self.0.overlays
    }

    pub fn optimization_metrics(&self) -> SceneOptimizationMetrics {
        SceneOptimizationMetrics {
            snapshot_rebuilds: self.0.snapshot_rebuilds.load(Ordering::Relaxed),
        }
    }

    /// A scene on a default terminal target, for tests that do not care about placement.
    #[cfg(test)]
    pub fn for_test() -> Self {
        Self::new(Arc::new(
            crate::vivid::target::TerminalTarget::new(crate::vivid::target::DisplayGeometry {
                viewport_width: 800,
                viewport_height: 600,
                columns: 80,
                rows: 24,
                cell_width: 10,
                cell_height: 25,
            })
            .expect("test geometry"),
        ))
    }
}

impl SharedScene {
    pub fn register_session(
        &self,
        session: SessionIdentity,
        target_generation: TargetGeneration,
    ) -> Result<(), &'static str> {
        target_generation.require_nonzero().map_err(|_| "target generation must be nonzero")?;
        let mut state = self.lock();
        state.invalidate_topology();
        if state.scenes.contains_key(&session) {
            return Err("session already exists");
        }
        if target_generation > state.target_generation {
            state.target_generation = target_generation;
            for scene in state.scenes.values_mut() {
                scene.target_generation = target_generation;
            }
        }
        let target_generation = state.target_generation;
        state.scenes.insert(
            session,
            SessionScene {
                status_revision: Default::default(),
                revision: SceneRevision::ZERO,
                target_generation,
                nodes: BTreeMap::new(),
                pending: BTreeMap::new(),
            },
        );
        self.0.changed.notify_all();
        Ok(())
    }

    /// Move every live session's scene onto a newly announced target generation.
    ///
    /// A scene commit names the target generation it was planned against, so the generation the
    /// scene validates commits against has to follow the presentation target. Leaving it behind
    /// rejects every commit that correctly names the new target as stale. The move is monotonic:
    /// an announcement can only carry the scene forward.
    pub fn advance_target_generation(&self, target_generation: TargetGeneration) {
        let mut state = self.lock();
        state.invalidate_topology();
        if state.target_generation < target_generation {
            state.target_generation = target_generation;
        }
        for scene in state.scenes.values_mut() {
            if scene.target_generation < target_generation {
                scene.target_generation = target_generation;
            }
        }
        self.0.changed.notify_all();
    }

    pub fn remove_session(&self, session: SessionIdentity) {
        let mut state = self.lock();
        state.invalidate_topology();
        state.surfaces.retain(|identity, _| identity.context().session() != session);
        state.tracks.retain(|identity, _| identity.surface().context().session() != session);
        state.scenes.remove(&session);
        state.anchors.retain(|identity, _| identity.context().session() != session);
        state.gone_anchors.retain(|identity| identity.context().session() != session);
        state.detached_sessions.remove(&session);
        state.retained_posters.retain(|poster| poster.anchor.context().session() != session);
        self.0.changed.notify_all();
    }

    /// End protocol authority while retaining only policy-permitted anchored visual posters.
    ///
    /// The retained objects are no longer addressable protocol state. They exist solely as
    /// terminal presentation snapshots and are reclaimed with their authenticated anchors.
    /// Suspend a session's state instead of destroying it.
    ///
    /// Security §7.1: unclean loss under cleanup policy one retains surface and track metadata,
    /// scene nodes, policies, descriptors, and the active-slot mapping, while marking every track
    /// channel detached and discarding decoded media. The retained state stays charged to the
    /// lease's reservation until resume or grace expiry, which is why nothing is released here.
    pub fn suspend_session(&self, session: SessionIdentity) {
        let mut state = self.lock();
        state.invalidate_topology();
        if !state.scenes.contains_key(&session) {
            return;
        }
        let owned = state
            .tracks
            .keys()
            .filter(|identity| identity.surface().context().session() == session)
            .copied()
            .collect::<Vec<_>>();
        for identity in owned {
            let Some(track) = state.tracks.get_mut(&identity) else {
                continue;
            };
            // Every channel needs a new generation and a fresh key or full unit after resume.
            let _ = track.state.detach();
            // Decoded output and ingress do not survive; a policy-permitted poster may, and it
            // is the surface's retained frame rather than a live decoder.
            track.playback = None;
            track.last_decoded_pts_us = None;
        }
        self.0.changed.notify_all();
    }

    /// Has this surface's active primary-video track presented for the current surface generation?
    ///
    /// Desktop §5.1 makes milestone bit 5 on the track's *current* channel generation a
    /// precondition of enabling input, and media §7 resets those bits on every channel advance, so
    /// a sticky bit from an older generation must not answer this.
    pub fn surface_has_presented(&self, identity: SurfaceIdentity) -> bool {
        let state = self.lock();
        let Some(surface) = state.surfaces.get(&identity) else {
            return false;
        };
        let Some(track_id) = surface.active_slots.get(&SLOT_PRIMARY_VIDEO) else {
            return false;
        };
        let Ok(key) = identity.track(*track_id) else {
            return false;
        };
        state
            .tracks
            .get(&key)
            .is_some_and(|track| track.state.milestones & MILESTONE_PRESENTED != 0)
    }

    /// Whether a suspended session's retained state is still present.
    pub fn is_registered(&self, session: SessionIdentity) -> bool {
        self.lock().scenes.contains_key(&session)
    }

    pub fn detach_session(&self, session: SessionIdentity) {
        let mut state = self.lock();
        state.invalidate_topology();
        let Some(scene) = state.scenes.get(&session) else {
            return;
        };
        let mut posters = Vec::new();
        let mut retained_pixels = 0_u64;
        // This session's own earlier posters are replaced below, so only other sessions' posters
        // count against the ceiling.
        let posters_kept = state
            .retained_posters
            .iter()
            .filter(|poster| poster.anchor.context().session() != session)
            .count();
        for node in scene.nodes.values() {
            if let Some((poster, pixels)) = retained_poster(&*self.0.target, &state, session, node)
                && retained_pixels.saturating_add(pixels) <= MAX_RETAINED_POSTER_PIXELS
                && posters_kept + posters.len() < MAX_RETAINED_POSTERS
            {
                retained_pixels = retained_pixels.saturating_add(pixels);
                posters.push(poster);
            }
        }

        let retained_anchors = posters.iter().map(|poster| poster.anchor).collect::<HashSet<_>>();
        state.surfaces.retain(|identity, _| identity.context().session() != session);
        state.tracks.retain(|identity, _| identity.surface().context().session() != session);
        state.scenes.remove(&session);
        state.anchors.retain(|identity, _| {
            identity.context().session() != session || retained_anchors.contains(identity)
        });
        state.gone_anchors.retain(|identity| identity.context().session() != session);
        state.retained_posters.retain(|poster| poster.anchor.context().session() != session);
        state.retained_posters.extend(posters);
        if retained_anchors.is_empty() {
            state.detached_sessions.remove(&session);
        } else {
            state.detached_sessions.insert(session);
        }
        gc_detached_sessions(&mut state);
        self.0.changed.notify_all();
    }

    pub fn remove_contexts(&self, session: SessionIdentity, contexts: &HashSet<u64>) {
        let mut state = self.lock();
        state.invalidate_topology();
        state.surfaces.retain(|identity, _| {
            identity.context().session() != session
                || !contexts.contains(&identity.context().context_id())
        });
        state.tracks.retain(|identity, _| {
            identity.surface().context().session() != session
                || !contexts.contains(&identity.surface().context().context_id())
        });
        if let Some(scene) = state.scenes.get_mut(&session) {
            let before = scene.nodes.len();
            scene.nodes.retain(|identity, node| {
                !contexts.contains(&identity.context().context_id())
                    && !contexts.contains(&node.surface_context_id)
            });
            scene.pending.retain(|(identity, _), _| !contexts.contains(&identity.context_id()));
            if scene.nodes.len() != before
                && let Ok(next) = scene.revision.advance()
            {
                scene.revision = next;
            }
        }
        state.anchors.retain(|identity, _| {
            identity.context().session() != session
                || !contexts.contains(&identity.context().context_id())
        });
        state.gone_anchors.retain(|identity| {
            identity.context().session() != session
                || !contexts.contains(&identity.context().context_id())
        });
        state.retained_posters.retain(|poster| {
            poster.anchor.context().session() != session
                || !contexts.contains(&poster.anchor.context().context_id())
        });
        gc_detached_sessions(&mut state);
        self.0.changed.notify_all();
    }

    pub fn anchor_positions(&self) -> Vec<(AnchorIdentity, usize, i32, bool)> {
        let state = self.lock();
        state
            .anchors
            .iter()
            .map(|(&identity, anchor)| (identity, anchor.column, anchor.line, anchor.alternate))
            .collect()
    }

    pub fn add_anchor(
        &self,
        identity: AnchorIdentity,
        column: usize,
        line: i32,
        alternate: bool,
    ) -> Result<(), &'static str> {
        let mut state = self.lock();
        state.invalidate_topology();
        if state.anchors.contains_key(&identity) || state.gone_anchors.contains(&identity) {
            return Err("anchor identity was already used");
        }
        state.anchors.insert(identity, TextAnchor { column, line, alternate });
        self.0.changed.notify_all();
        Ok(())
    }

    pub fn anchor_status(&self, identity: AnchorIdentity) -> (u64, Option<(usize, i32, bool)>) {
        let state = self.lock();
        if let Some(anchor) = state.anchors.get(&identity) {
            (1, Some((anchor.column, anchor.line, anchor.alternate)))
        } else if state.gone_anchors.contains(&identity) {
            (2, None)
        } else {
            (0, None)
        }
    }

    pub fn apply_anchor_resize(
        &self,
        positions: impl IntoIterator<Item = (AnchorIdentity, Option<(usize, i32, bool)>)>,
    ) -> Vec<AnchorIdentity> {
        let mut state = self.lock();
        state.invalidate_topology();
        let mut removed = Vec::new();
        for (identity, position) in positions {
            match (state.anchors.get_mut(&identity), position) {
                (Some(anchor), Some((column, line, alternate))) => {
                    *anchor = TextAnchor { column, line, alternate };
                },
                (Some(_), None) => removed.push(identity),
                _ => {},
            }
        }
        remove_anchors(&mut state, &removed);
        self.0.changed.notify_all();
        removed
    }

    /// Move terminal-semantic anchors with a grid scroll. Positive `lines` moves content up.
    pub fn scroll_anchors(
        &self,
        origin: i32,
        end: i32,
        lines: i32,
        history_size: usize,
    ) -> Vec<AnchorIdentity> {
        if lines == 0 || origin >= end {
            return Vec::new();
        }
        let minimum_line = -(history_size.min(i32::MAX as usize) as i32);
        let mut state = self.lock();
        state.invalidate_topology();
        let mut removed = Vec::new();
        for (&identity, anchor) in &mut state.anchors {
            let old = anchor.line;
            let next = if lines > 0 {
                if origin == 0 && old < end {
                    Some(old.saturating_sub(lines))
                } else if (origin..end).contains(&old) {
                    (old >= origin.saturating_add(lines)).then_some(old.saturating_sub(lines))
                } else {
                    Some(old)
                }
            } else if (origin..end).contains(&old) {
                let amount = lines.saturating_abs();
                (old < end.saturating_sub(amount)).then_some(old.saturating_add(amount))
            } else {
                Some(old)
            };
            match next {
                Some(line) if line >= minimum_line => anchor.line = line,
                _ => removed.push(identity),
            }
        }
        remove_anchors(&mut state, &removed);
        self.0.changed.notify_all();
        removed
    }

    pub fn clear_terminal(&self) -> Vec<AnchorIdentity> {
        let mut state = self.lock();
        state.invalidate_topology();
        let removed = state
            .anchors
            .iter()
            .filter_map(|(&identity, anchor)| {
                (anchor.alternate == state.alternate_screen).then_some(identity)
            })
            .collect::<Vec<_>>();
        remove_anchors(&mut state, &removed);
        self.0.changed.notify_all();
        removed
    }

    pub fn set_alternate_screen(&self, alternate: bool) -> Vec<AnchorIdentity> {
        let mut state = self.lock();
        if state.alternate_screen == alternate {
            return Vec::new();
        }
        state.invalidate_topology();
        state.alternate_screen = alternate;
        let removed = if alternate {
            Vec::new()
        } else {
            state
                .anchors
                .iter()
                .filter_map(|(&identity, anchor)| anchor.alternate.then_some(identity))
                .collect::<Vec<_>>()
        };
        remove_anchors(&mut state, &removed);
        self.0.changed.notify_all();
        removed
    }

    pub fn create_surface(
        &self,
        identity: SurfaceIdentity,
        definition: SurfaceDefinition,
    ) -> Result<SurfaceStatus, &'static str> {
        definition.validate().map_err(|_| "invalid surface definition")?;
        self.0.target.validate_surface(&definition)?;
        if definition.context_id != identity.context().context_id()
            || definition.surface_id != identity.surface_id()
        {
            return Err("surface owner does not match complete identity");
        }
        let mut state = self.lock();
        state.invalidate_topology();
        if !state.scenes.contains_key(&identity.context().session()) {
            return Err("owning session does not exist");
        }
        if state.surfaces.contains_key(&identity) {
            return Err("surface already exists");
        }
        let surface = Surface {
            definition,
            revision: SurfaceRevision::ONE,
            generation: SurfaceGeneration::ONE,
            active_slots: BTreeMap::new(),
            lifecycle: 1,
        };
        let status = surface_status(identity, &surface);
        state.surfaces.insert(identity, surface);
        self.0.changed.notify_all();
        Ok(status)
    }

    pub fn update_surface(
        &self,
        identity: SurfaceIdentity,
        expected_revision: SurfaceRevision,
        expected_generation: SurfaceGeneration,
        replacement: SurfaceDefinition,
    ) -> Result<SurfaceStatus, &'static str> {
        replacement.validate().map_err(|_| "invalid surface replacement")?;
        self.0.target.validate_surface(&replacement)?;
        let mut state = self.lock();
        state.invalidate_capture();
        let surface = state.surfaces.get_mut(&identity).ok_or("surface does not exist")?;
        if surface.revision != expected_revision || surface.generation != expected_generation {
            return Err("stale surface revision or generation");
        }
        if replacement.context_id != identity.context().context_id()
            || replacement.surface_id != identity.surface_id()
            || replacement.semantic_profile != surface.definition.semantic_profile
            || replacement.coordinate_model != surface.definition.coordinate_model
        {
            return Err("surface update changes immutable identity or profile");
        }
        if replacement.policy & surface.definition.policy != surface.definition.policy {
            return Err("surface policy update is not monotonic");
        }
        let mapping_changed = replacement.logical_width != surface.definition.logical_width
            || replacement.logical_height != surface.definition.logical_height
            || replacement.scale_numerator != surface.definition.scale_numerator
            || replacement.scale_denominator != surface.definition.scale_denominator
            || replacement.rotation != surface.definition.rotation
            || replacement.profile_parameters != surface.definition.profile_parameters;
        surface.revision = surface.revision.advance().map_err(|_| "surface revision exhausted")?;
        if mapping_changed {
            surface.generation =
                surface.generation.advance().map_err(|_| "surface generation exhausted")?;
        }
        surface.definition = replacement;
        let result = surface_status(identity, surface);
        self.0.changed.notify_all();
        Ok(result)
    }

    pub fn destroy_surface(&self, identity: SurfaceIdentity) -> Result<(), &'static str> {
        let mut state = self.lock();
        state.invalidate_topology();
        if state.surfaces.remove(&identity).is_none() {
            return Err("surface does not exist");
        }
        state.tracks.retain(|key, _| key.surface() != identity);
        if let Some(scene) = state.scenes.get_mut(&identity.context().session()) {
            let before = scene.nodes.len();
            scene.nodes.retain(|_, node| {
                node.surface_context_id != identity.context().context_id()
                    || node.surface_id != identity.surface_id()
            });
            if scene.nodes.len() != before {
                scene.revision =
                    scene.revision.advance().map_err(|_| "scene revision exhausted")?;
            }
        }
        self.0.changed.notify_all();
        Ok(())
    }

    pub fn surface_status(&self, identity: SurfaceIdentity) -> Option<SurfaceStatus> {
        self.lock().surfaces.get(&identity).map(|surface| surface_status(identity, surface))
    }

    pub fn surface_keys(&self) -> Vec<SurfaceIdentity> {
        let state = self.lock();
        let mut keys = state
            .surfaces
            .keys()
            .filter(|identity| !state.detached_sessions.contains(&identity.context().session()))
            .copied()
            .collect::<Vec<_>>();
        keys.sort();
        keys
    }

    pub fn create_track(
        &self,
        identity: TrackIdentity,
        configuration: TrackConfiguration,
    ) -> Result<TrackStatus, &'static str> {
        configuration.validate(false).map_err(|_| "invalid track configuration")?;
        if configuration.context_id != identity.surface().context().context_id()
            || configuration.surface_id != identity.surface().surface_id()
            || configuration.track_id != identity.track_id()
        {
            return Err("track owner does not match complete identity");
        }
        if configuration.slot > vivid_sdk::SLOT_VECTOR && configuration.slot < 32 {
            return Err("reserved surface slot");
        }
        if configuration.slot >= 32 {
            return Err("auxiliary slots are unsupported by the terminal target");
        }
        let mut state = self.lock();
        state.invalidate_topology();
        if !state.surfaces.contains_key(&identity.surface()) {
            return Err("owning surface does not exist");
        }
        if state.tracks.contains_key(&identity) {
            return Err("track already exists");
        }
        let track = Track {
            instance: Arc::new(()),
            configuration,
            state: TrackState::new(),
            lifecycle: 1,
            frame: None,
            last_decoded_pts_us: None,
            last_presented_pts_us: None,
            last_presentation_id: 0,
            last_media_record_sequence: 0,
            maximum_channel_bytes: 0,
            maximum_channel_records: 0,
            playback: None,
            metrics: TrackMetrics::default(),
            audio_gain: AudioGain::UNITY,
        };
        let status = track_status(identity, &track);
        state.tracks.insert(identity, track);
        self.0.changed.notify_all();
        Ok(status)
    }

    pub fn destroy_track(&self, identity: TrackIdentity) -> Result<(), &'static str> {
        let mut state = self.lock();
        state.invalidate_topology();
        if state.tracks.remove(&identity).is_none() {
            return Err("track does not exist");
        }
        if let Some(surface) = state.surfaces.get_mut(&identity.surface()) {
            let slots = surface.active_slots.len();
            surface.active_slots.retain(|_, track_id| *track_id != identity.track_id());
            // Only a vacated slot mutates the surface. Advancing the revision for a track that
            // held no slot moves presenter truth away from the revision the producer holds, with
            // nothing said about it, and the producer's next surface update is rejected as stale.
            // Retiring a replaced track is exactly that case.
            if surface.active_slots.len() != slots {
                surface.revision =
                    surface.revision.advance().map_err(|_| "surface revision exhausted")?;
            }
        }
        self.0.changed.notify_all();
        Ok(())
    }

    pub fn activate_tracks(
        &self,
        surface_identity: SurfaceIdentity,
        expected_revision: SurfaceRevision,
        bindings: &[(u64, u64, ChannelGeneration, u64)],
    ) -> Result<SurfaceStatus, &'static str> {
        let mut state = self.lock();
        state.invalidate_topology();
        let surface = state.surfaces.get(&surface_identity).ok_or("surface does not exist")?;
        if surface.revision != expected_revision {
            return Err("stale surface revision");
        }
        let mut candidate = surface.active_slots.clone();
        for &(slot, track_id, expected_generation, required_milestone) in bindings {
            if slot > vivid_sdk::SLOT_VECTOR || slot == 0 {
                return Err("unsupported surface slot");
            }
            if track_id == 0 {
                if expected_generation != ChannelGeneration::ZERO || required_milestone != 0 {
                    return Err("cleared slot has a generation or milestone");
                }
                candidate.remove(&slot);
                continue;
            }
            let track_identity =
                surface_identity.track(track_id).map_err(|_| "track does not exist")?;
            let track = state.tracks.get(&track_identity).ok_or("track does not exist")?;
            if track.lifecycle == 6 {
                return Err("track was lost before slot activation");
            }
            if track.configuration.slot != slot {
                return Err("track configuration does not permit the requested slot");
            }
            if track.state.channel_generation != expected_generation {
                return Err("slot activation names a stale channel generation");
            }
            if required_milestone.count_ones() != 1
                || track.state.milestones & required_milestone == 0
            {
                return Err("track has not reached the required activation milestone");
            }
            if track.lifecycle != 1 {
                return Err("track lifecycle is not eligible for slot activation");
            }
            candidate.insert(slot, track_id);
        }
        let surface = state.surfaces.get_mut(&surface_identity).unwrap();
        surface.active_slots = candidate;
        surface.revision = surface.revision.advance().map_err(|_| "surface revision exhausted")?;
        let status = surface_status(surface_identity, surface);
        self.0.changed.notify_all();
        Ok(status)
    }

    pub fn track_status(&self, identity: TrackIdentity) -> Option<TrackStatus> {
        self.lock().tracks.get(&identity).map(|track| track_status(identity, track))
    }

    pub fn latest_frame(&self, identity: TrackIdentity) -> Option<Arc<Frame>> {
        self.lock().tracks.get(&identity).and_then(|track| track.frame.clone())
    }

    /// The exact start this track's current media epoch was told to resume at, if any.
    pub fn playback_start_pts_us(&self, identity: TrackIdentity) -> Option<i64> {
        self.lock().tracks.get(&identity).and_then(|track| {
            track
                .playback
                .filter(|playback| playback.start_media_epoch == track.state.media_epoch)
                .map(|playback| playback.start_pts_us)
        })
    }

    pub fn playback_state(
        &self,
        identity: TrackIdentity,
        audio_pts: Option<i64>,
    ) -> Option<(u64, i64)> {
        let state = self.lock();
        let track = state.tracks.get(&identity)?;
        let clock = track.playback?;
        if clock.start_media_epoch != track.state.media_epoch {
            return None;
        }
        Some((
            if clock.synchronized_pending {
                1
            } else if clock.started_at.is_some() {
                2
            } else {
                3
            },
            if clock.positioned_paused {
                clock.start_pts_us
            } else {
                audio_pts.unwrap_or_else(|| clock.current_pts_us())
            },
        ))
    }

    /// Paused video uses the frozen scene clock, including one picture that brackets a seek.
    /// The audio gate cannot release it: a paused device intentionally consumes no samples.
    pub fn paused_frame_due(
        &self,
        identity: TrackIdentity,
        generation: ChannelGeneration,
        pts_us: i64,
    ) -> Result<bool, &'static str> {
        let state = self.lock();
        let track = state.tracks.get(&identity).ok_or("track does not exist")?;
        track.check_pacing_channel(generation)?;
        let Some(clock) = track.playback else {
            return Ok(false);
        };
        Ok(clock.started_at.is_none()
            && clock.start_media_epoch == track.state.media_epoch
            && (pts_us <= clock.current_pts_us()
                || track.frame.as_ref().is_none_or(|frame| frame.pts_us < clock.start_pts_us)))
    }

    /// Where the track's clock reads now, which a paused clock holds at its start.
    #[cfg(test)]
    pub fn playback_position_pts_us(&self, identity: TrackIdentity) -> Option<i64> {
        self.lock()
            .tracks
            .get(&identity)
            .and_then(|track| track.playback.map(PlaybackClock::current_pts_us))
    }

    /// Checks one complete overlay binding under the scene lock.
    pub(super) fn overlay_binding(
        &self,
        identity: SurfaceIdentity,
        submission: vivid_protocol::overlay::wire::Submission,
    ) -> Option<TargetGeneration> {
        self.lock().overlay_binding(identity, submission)
    }

    /// Holds source authority stable through final overlay receipt publication.
    pub(super) fn admit_overlay(
        &self,
        target_generation: u64,
        bindings: impl IntoIterator<
            Item = (SurfaceIdentity, vivid_protocol::overlay::wire::Submission, TargetGeneration),
        >,
    ) -> Option<OverlayAdmission<'_>> {
        let state = self.lock();
        if self.target().generation() != target_generation
            || !bindings.into_iter().all(|(surface, submission, target)| {
                state.overlay_binding(surface, submission) == Some(target)
            })
        {
            return None;
        }
        Some(OverlayAdmission { _state: state })
    }

    pub fn active_track(
        &self,
        surface_identity: SurfaceIdentity,
        slot: u64,
    ) -> Option<TrackIdentity> {
        let state = self.lock();
        let track_id = *state.surfaces.get(&surface_identity)?.active_slots.get(&slot)?;
        let identity = surface_identity.track(track_id).ok()?;
        state.tracks.get(&identity).is_some_and(|track| track.lifecycle == 1).then_some(identity)
    }

    pub fn track_keys(&self) -> Vec<TrackIdentity> {
        let state = self.lock();
        let mut keys = state
            .tracks
            .keys()
            .filter(|identity| {
                !state.detached_sessions.contains(&identity.surface().context().session())
            })
            .copied()
            .collect::<Vec<_>>();
        keys.sort();
        keys
    }

    pub fn accept_channel(
        &self,
        identity: TrackIdentity,
        generation: ChannelGeneration,
        maximum_bytes: u64,
        maximum_records: u64,
    ) -> Result<TrackStatus, &'static str> {
        if maximum_bytes == 0 || maximum_records == 0 {
            return Err("channel flow maxima must be positive");
        }
        let mut state = self.lock();
        let track = state.tracks.get_mut(&identity).ok_or("track does not exist")?;
        if track.state.channel_generation != generation || track.lifecycle != 1 {
            return Err("stale channel generation");
        }
        track
            .state
            .accept_channel(
                generation,
                maximum_bytes,
                maximum_records,
                track.configuration.maximum_record_body,
            )
            .map_err(|_| "channel flow is not admissible")?;
        track.maximum_channel_bytes = maximum_bytes;
        track.maximum_channel_records = maximum_records;
        let result = track_status(identity, track);
        self.0.changed.notify_all();
        Ok(result)
    }

    pub fn advance_channel(&self, identity: TrackIdentity) -> Result<TrackStatus, &'static str> {
        let mut state = self.lock();
        state.invalidate_topology();
        let track = state.tracks.get_mut(&identity).ok_or("track does not exist")?;
        let current = track.state.channel_generation;
        let next = current.advance().map_err(|_| "channel generation exhausted")?;
        track
            .state
            .advance_channel(current, next)
            .map_err(|_| "channel generation could not advance")?;
        track.maximum_channel_bytes = 0;
        track.maximum_channel_records = 0;
        track.last_media_record_sequence = 0;
        track.frame = None;
        let result = track_status(identity, track);
        self.0.changed.notify_all();
        Ok(result)
    }

    pub fn set_audio_gain(
        &self,
        identity: TrackIdentity,
        gain: AudioGain,
    ) -> Result<TrackStatus, &'static str> {
        let mut state = self.lock();
        let track = state.tracks.get_mut(&identity).ok_or("track does not exist")?;
        if !matches!(track.configuration.kind, KindConfiguration::Audio(_)) {
            return Err("audio gain requires an audio track");
        }
        track.audio_gain = gain;
        track.state.revision =
            track.state.revision.advance().map_err(|_| "track revision exhausted")?;
        let result = track_status(identity, track);
        self.0.changed.notify_all();
        Ok(result)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "these established rendering and protocol entry points carry independently required context"
    )]
    pub fn publish_frame(
        &self,
        identity: TrackIdentity,
        generation: ChannelGeneration,
        body_length: u32,
        media_epoch: u32,
        media_id: u64,
        random_access: bool,
        record_sequence: u64,
        frame: Frame,
    ) -> Result<(), &'static str> {
        let expected_len = usize::try_from(
            u64::from(frame.width)
                .checked_mul(u64::from(frame.height))
                .and_then(|value| value.checked_mul(4))
                .ok_or("decoded frame dimensions overflow")?,
        )
        .map_err(|_| "decoded frame is too large")?;
        if frame.width == 0
            || frame.height == 0
            || frame.rgba.len() != expected_len
            || frame.sar_num == 0
            || frame.sar_den == 0
        {
            return Err("invalid decoded frame");
        }
        self.admit_media(
            identity,
            generation,
            body_length,
            media_epoch,
            media_id,
            random_access,
            record_sequence,
        )?;
        self.publish_decoded_frame(identity, generation, frame)
    }

    pub fn detach_channel(
        &self,
        identity: TrackIdentity,
        generation: ChannelGeneration,
    ) -> Result<(), &'static str> {
        let mut state = self.lock();
        state.invalidate_topology();
        let track = state.tracks.get_mut(&identity).ok_or("track does not exist")?;
        if track.state.channel_generation != generation || track.lifecycle != 1 {
            return Err("stale channel generation");
        }
        track.state.detach().map_err(|_| "track revision exhausted")?;
        self.0.changed.notify_all();
        Ok(())
    }

    /// Assets consume channel credit and participate in ordered EOS without advancing scene IDs.
    pub fn admit_vector_asset(
        &self,
        identity: TrackIdentity,
        generation: ChannelGeneration,
        body_length: u32,
        sequence: u64,
    ) -> Result<(), &'static str> {
        let mut state = self.lock();
        let track = state.tracks.get_mut(&identity).ok_or("track does not exist")?;
        if track.state.channel_generation != generation
            || track.lifecycle != 1
            || track.state.milestones & MILESTONE_CHANNEL_DETACHED != 0
            || !matches!(track.configuration.kind, KindConfiguration::VectorScene(_))
            || sequence <= track.last_media_record_sequence
            || sequence <= 1
        {
            return Err("invalid vector asset attachment or sequence");
        }
        track
            .state
            .flow
            .admit(body_length)
            .map_err(|_| "vector asset exceeds channel allowance")?;
        track.last_media_record_sequence = sequence;
        Ok(())
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "these established rendering and protocol entry points carry independently required context"
    )]
    pub fn admit_media(
        &self,
        identity: TrackIdentity,
        generation: ChannelGeneration,
        body_length: u32,
        media_epoch: u32,
        media_id: u64,
        random_access: bool,
        record_sequence: u64,
    ) -> Result<(), &'static str> {
        if record_sequence <= 1 {
            return Err("media record sequence does not follow CHANNEL_OPEN");
        }
        let mut state = self.lock();
        let track = state.tracks.get_mut(&identity).ok_or("track does not exist")?;
        if track.state.channel_generation != generation
            || track.lifecycle != 1
            || track.state.milestones & MILESTONE_CHANNEL_DETACHED != 0
        {
            return Err("stale channel generation");
        }
        track
            .state
            .admit_media(vivid_protocol::track::ReceivedMedia {
                generation,
                body_length,
                epoch: media_epoch,
                media_id,
                random_access,
            })
            .map_err(|_| "stale media epoch, media ID, or flow allowance")?;
        track.last_media_record_sequence = record_sequence;
        self.0.changed.notify_all();
        Ok(())
    }

    pub fn publish_decoded_frame(
        &self,
        identity: TrackIdentity,
        generation: ChannelGeneration,
        frame: Frame,
    ) -> Result<(), &'static str> {
        let expected_len = usize::try_from(
            u64::from(frame.width)
                .checked_mul(u64::from(frame.height))
                .and_then(|value| value.checked_mul(4))
                .ok_or("decoded frame dimensions overflow")?,
        )
        .map_err(|_| "decoded frame is too large")?;
        if frame.width == 0
            || frame.height == 0
            || frame.rgba.len() != expected_len
            || frame.sar_num == 0
            || frame.sar_den == 0
        {
            return Err("invalid decoded frame");
        }
        let mut state = self.lock();
        let frame = Arc::new(frame);
        let replacing = {
            let track = state.tracks.get_mut(&identity).ok_or("track does not exist")?;
            if track.state.channel_generation != generation
                || track.lifecycle != 1
                || track.state.milestones & MILESTONE_CHANNEL_DETACHED != 0
            {
                return Err("stale channel generation");
            }
            track.last_decoded_pts_us = Some(frame.pts_us);
            track.metrics.decoded_frames = track.metrics.decoded_frames.saturating_add(1);
            let replacing = track.frame.is_some();
            track.frame = Some(frame.clone());
            track.state.milestones |= MILESTONE_OUTPUT_READY;
            track.state.revision =
                track.state.revision.advance().map_err(|_| "track revision exhausted")?;
            replacing
        };
        if replacing {
            state.replace_cached_frame(identity, frame);
        } else {
            state.content_revision = state.content_revision.wrapping_add(1);
            state.invalidate_topology();
        }
        self.0.changed.notify_all();
        Ok(())
    }

    pub fn record_late_video_discard(
        &self,
        identity: TrackIdentity,
        frames: u64,
        requested_keyframe: bool,
    ) -> Result<(), &'static str> {
        let mut state = self.lock();
        let track = state.tracks.get_mut(&identity).ok_or("track does not exist")?;
        track.metrics.discarded_late_frames =
            track.metrics.discarded_late_frames.saturating_add(frames);
        if requested_keyframe {
            track.metrics.latency_keyframe_requests =
                track.metrics.latency_keyframe_requests.saturating_add(1);
        }
        Ok(())
    }

    pub fn record_audio_rebase(&self, identity: TrackIdentity) -> Result<(), &'static str> {
        let mut state = self.lock();
        let track = state.tracks.get_mut(&identity).ok_or("track does not exist")?;
        track.metrics.audio_rebases = track.metrics.audio_rebases.saturating_add(1);
        Ok(())
    }

    /// Lose only the channel generation that actually failed.
    ///
    /// An older channel can observe EOF after `ADVANCE_CHANNEL` has already installed and opened
    /// its replacement. Treating that late EOF as track-wide loss destroys the replacement and
    /// sends the producer a stale `TRACK_LOST` event.
    pub fn lose_track(
        &self,
        identity: TrackIdentity,
        generation: ChannelGeneration,
    ) -> Result<Option<TrackStatus>, &'static str> {
        let mut state = self.lock();
        state.invalidate_topology();
        let track = state.tracks.get_mut(&identity).ok_or("track does not exist")?;
        if track.state.channel_generation != generation || track.lifecycle != 1 {
            return Ok(None);
        }
        track.lifecycle = 6;
        track.state.milestones = 0;
        track.state.lose().map_err(|_| "track revision exhausted")?;
        let status = track_status(identity, track);
        self.0.changed.notify_all();
        Ok(Some(status))
    }

    pub fn mark_output_ready(
        &self,
        identity: TrackIdentity,
        generation: ChannelGeneration,
    ) -> Result<(), &'static str> {
        let mut state = self.lock();
        let track = state.tracks.get_mut(&identity).ok_or("track does not exist")?;
        if track.state.channel_generation != generation
            || track.lifecycle != 1
            || track.state.milestones & MILESTONE_CHANNEL_DETACHED != 0
        {
            return Err("stale channel generation");
        }
        if track.state.milestones & MILESTONE_OUTPUT_READY == 0 {
            track.state.milestones |= MILESTONE_OUTPUT_READY;
            track.state.revision =
                track.state.revision.advance().map_err(|_| "track revision exhausted")?;
            self.0.changed.notify_all();
        }
        Ok(())
    }

    pub fn start_playback(
        &self,
        identity: TrackIdentity,
        start_pts_us: i64,
    ) -> Result<(), &'static str> {
        self.configure_playback(identity, start_pts_us, vivid_sdk::StartPolicy::AfterMinimumBuffer)
    }

    pub fn configure_playback(
        &self,
        identity: TrackIdentity,
        start_pts_us: i64,
        policy: vivid_sdk::StartPolicy,
    ) -> Result<(), &'static str> {
        let mut state = self.lock();
        let master = state.tracks.get(&identity).ok_or("track does not exist")?;
        if master.configuration.mode != TrackMode::Timed || master.lifecycle != 1 {
            return Err("PLAY requires a live timed track");
        }
        let active = state
            .surfaces
            .get(&identity.surface())
            .ok_or("surface does not exist")?
            .active_slots
            .values()
            .copied()
            .filter_map(|track_id| identity.surface().track(track_id).ok())
            .filter(|id| {
                state.tracks.get(id).is_some_and(|track| {
                    track.configuration.mode == TrackMode::Timed && track.lifecycle == 1
                })
            })
            .collect::<Vec<_>>();
        if active.is_empty() {
            return Err("PLAY surface has no active timed tracks");
        }
        let paused = policy == vivid_sdk::StartPolicy::Paused;
        if paused
            && (!active.contains(&identity)
                || active.iter().any(|id| {
                    state.tracks[id].playback.is_some_and(|clock| {
                        clock.started_at.is_some() || clock.synchronized_pending
                    })
                }))
        {
            return Err("PLAY positioning needs a paused timed group");
        }
        if active.iter().any(|id| state.tracks[id].state.revision.advance().is_err()) {
            return Err("track revision exhausted");
        }
        let synchronized = policy == vivid_sdk::StartPolicy::Synchronized;
        for candidate in active {
            let track = state.tracks.get_mut(&candidate).expect("validated timed track");
            let mut clock = PlaybackClock::started(start_pts_us, track.state.media_epoch);
            if synchronized || paused {
                clock.started_at = None;
                clock.synchronized_pending = synchronized;
                clock.positioned_paused = paused;
                track.state.milestones &= !MILESTONE_CLOCK_STARTED;
            } else {
                track.state.milestones |= MILESTONE_CLOCK_STARTED;
            }
            track.playback = Some(clock);
            track.state.revision = track.state.revision.advance().expect("validated revision");
        }
        self.0.changed.notify_all();
        Ok(())
    }

    /// Release one surface's pending start only after all current video outputs are eligible.
    /// Audio readiness is sampled from its independently bounded device queue by the caller.
    pub fn try_start_synchronized(&self, identity: TrackIdentity, audio_ready: bool) -> bool {
        if !audio_ready {
            return false;
        }
        let mut state = self.lock();
        let Some(surface) = state.surfaces.get(&identity.surface()) else {
            return false;
        };
        let members = surface
            .active_slots
            .values()
            .filter_map(|id| identity.surface().track(*id).ok())
            .collect::<Vec<_>>();
        let pending = members.iter().any(|id| {
            state
                .tracks
                .get(id)
                .is_some_and(|track| track.playback.is_some_and(|clock| clock.synchronized_pending))
        });
        if !pending
            || members.iter().any(|id| {
                state.tracks.get(id).is_some_and(|track| {
                    let Some(clock) = track.playback else {
                        return false;
                    };
                    clock.synchronized_pending
                        && (clock.start_media_epoch != track.state.media_epoch
                            || (matches!(track.configuration.kind, KindConfiguration::Video(_))
                                && track
                                    .frame
                                    .as_ref()
                                    .is_none_or(|frame| frame.pts_us < clock.start_pts_us)
                                && track.state.milestones & MILESTONE_BUFFERED_ENDED == 0))
                })
            })
        {
            return false;
        }
        let now = Instant::now();
        if members.iter().any(|id| {
            state.tracks.get(id).is_some_and(|track| {
                track.playback.is_some_and(|clock| clock.synchronized_pending)
                    && track.state.revision.advance().is_err()
            })
        }) {
            return false;
        }
        for id in members {
            if let Some(track) = state.tracks.get_mut(&id)
                && let Some(clock) = track.playback.as_mut()
                && clock.synchronized_pending
            {
                clock.synchronized_pending = false;
                clock.started_at = Some(now);
                track.state.milestones |= MILESTONE_CLOCK_STARTED;
                track.state.revision = track.state.revision.advance().expect("checked revision");
            }
        }
        self.0.changed.notify_all();
        true
    }

    pub fn pause_playback(&self, identity: TrackIdentity) -> Result<(), &'static str> {
        self.pause_playback_at(identity, None)
    }

    pub fn pause_playback_at(
        &self,
        identity: TrackIdentity,
        audio_pts: Option<i64>,
    ) -> Result<(), &'static str> {
        let mut state = self.lock();
        let surface = identity.surface();
        if !state.tracks.contains_key(&identity) {
            return Err("track does not exist");
        }
        for track in state
            .tracks
            .iter_mut()
            .filter_map(|(candidate, track)| (candidate.surface() == surface).then_some(track))
        {
            if let Some(playback) = track.playback.as_mut() {
                playback.synchronized_pending = false;
            }
            if let Some(playback) = track.playback.as_mut()
                && let Some(started) = playback.started_at.take()
            {
                playback.played_before_pause =
                    playback.played_before_pause.saturating_add(started.elapsed());
                if let Some(pts) = audio_pts {
                    // Preserve PLAY's target separately from the physical pause observation.
                    // Changing the target here could release another future picture after PAUSE.
                    playback.paused_pts_us = Some(pts);
                }
                track.state.revision =
                    track.state.revision.advance().map_err(|_| "track revision exhausted")?;
            }
        }
        self.0.changed.notify_all();
        Ok(())
    }

    pub fn flush_playback(
        &self,
        identity: TrackIdentity,
        new_epoch: u32,
    ) -> Result<(), &'static str> {
        let mut state = self.lock();
        state.invalidate_topology();
        let track = state.tracks.get_mut(&identity).ok_or("track does not exist")?;
        if track.configuration.mode != TrackMode::Timed || new_epoch <= track.state.media_epoch {
            return Err("FLUSH requires a greater epoch on a timed track");
        }
        track.playback = None;
        track.frame = None;
        track.state.media_epoch = new_epoch;
        track.state.milestones &= MILESTONE_CHANNEL_ACCEPTED;
        track.state.revision =
            track.state.revision.advance().map_err(|_| "track revision exhausted")?;
        self.0.changed.notify_all();
        Ok(())
    }

    pub fn mark_eos(
        &self,
        identity: TrackIdentity,
        generation: ChannelGeneration,
        media_epoch: u32,
        last_media_record_sequence: u64,
    ) -> Result<(), &'static str> {
        let mut state = self.lock();
        let track = state.tracks.get_mut(&identity).ok_or("track does not exist")?;
        if track.state.channel_generation != generation
            || track.state.media_epoch != media_epoch
            || track.last_media_record_sequence != last_media_record_sequence
        {
            return Err("CHANNEL_EOS does not match accepted channel progress");
        }
        if let Some(playback) = track.playback.as_mut() {
            playback.eos = true;
        }
        track.state.milestones |= MILESTONE_EOS_ACCEPTED;
        track.state.revision =
            track.state.revision.advance().map_err(|_| "track revision exhausted")?;
        self.0.changed.notify_all();
        Ok(())
    }

    pub fn mark_buffered_ended(
        &self,
        identity: TrackIdentity,
        generation: ChannelGeneration,
    ) -> Result<(), &'static str> {
        let mut state = self.lock();
        let track = state.tracks.get_mut(&identity).ok_or("track does not exist")?;
        if track.state.channel_generation != generation {
            return Err("stale channel generation");
        }
        track.state.milestones |= MILESTONE_EOS_ACCEPTED | MILESTONE_BUFFERED_ENDED;
        track.state.revision =
            track.state.revision.advance().map_err(|_| "track revision exhausted")?;
        self.0.changed.notify_all();
        Ok(())
    }

    /// Pace decoded timed output against the surface-group PLAY clock.
    ///
    /// Every output released by the first output-bearing record is admitted immediately so the
    /// producer can finish that record, observe `MILESTONE_OUTPUT_READY`, and issue PLAY without
    /// a startup deadlock. Output from subsequent records is paced against the playback clock.
    pub fn wait_until_due(
        &self,
        identity: TrackIdentity,
        generation: ChannelGeneration,
        pts_us: i64,
        priming_record: bool,
    ) -> Result<(), &'static str> {
        let mut state = self.lock();
        loop {
            let track = state.tracks.get(&identity).ok_or("track does not exist")?;
            track.check_pacing_channel(generation)?;
            if track.configuration.mode != TrackMode::Timed
                || track.frame.is_none()
                || pts_us == i64::MIN
            {
                return Ok(());
            }
            let Some(playback) = track.playback else {
                if priming_record {
                    // Before PLAY, every output released by the first output-bearing encoded
                    // record must finish so the producer can observe OUTPUT_READY. A seek can
                    // publish PLAY(target) before pre-roll, in which case only the first target
                    // frame primes immediately and later outputs from that record obey the clock.
                    return Ok(());
                }
                // Once one decoded output has primed the track, hold subsequent output until PLAY.
                // Otherwise a fast channel can decode an entire file before the producer observes
                // OUTPUT_READY and atomically activates the timed slots.
                state = self.0.changed.wait(state).unwrap_or_else(|poisoned| poisoned.into_inner());
                continue;
            };
            let remaining = pts_us.saturating_sub(playback.current_pts_us());
            if remaining <= 0 {
                return Ok(());
            }
            // A seek target can fall between pictures. Replacement tracks may already hold a
            // pre-target priming picture, so release the first target-or-later picture once,
            // without moving the exact frozen clock that audio and resume must retain.
            if playback.started_at.is_none()
                && track.frame.as_ref().is_none_or(|frame| frame.pts_us < playback.start_pts_us)
                && pts_us >= playback.start_pts_us
            {
                return Ok(());
            }
            // A paused clock cannot reach this output by itself, but it must not be waited on
            // indefinitely either: a relay pauses the clock it forwards without flushing it, and a
            // wait that only a notification can end deadlocks the whole surface behind whichever
            // PLAY that relay decided to skip. Re-check on the same bounded interval as a running
            // clock, so the reader always makes progress on its own.
            let wait = Duration::from_micros(u64::try_from(remaining).unwrap_or(u64::MAX))
                .min(Duration::from_millis(20));
            let result = self
                .0
                .changed
                .wait_timeout(state, wait)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state = result.0;
        }
    }

    pub fn return_channel_capacity(
        &self,
        identity: TrackIdentity,
        generation: ChannelGeneration,
        body_bytes: u64,
        records: u64,
    ) -> Result<(u64, u64), &'static str> {
        let mut state = self.lock();
        let track = state.tracks.get_mut(&identity).ok_or("track does not exist")?;
        if track.state.channel_generation != generation || track.lifecycle != 1 {
            return Err("stale channel generation");
        }
        let maximum_bytes = track
            .state
            .flow
            .maximum_body_bytes
            .checked_add(body_bytes)
            .ok_or("channel byte maximum exhausted")?;
        let maximum_records = track
            .state
            .flow
            .maximum_media_records
            .checked_add(records)
            .ok_or("channel record maximum exhausted")?;
        track.state.flow.raise_maxima(maximum_bytes, maximum_records);
        track.maximum_channel_bytes = maximum_bytes;
        track.maximum_channel_records = maximum_records;
        Ok((maximum_bytes, maximum_records))
    }

    pub fn begin_transaction(
        &self,
        context: ContextIdentity,
        transaction_id: u64,
    ) -> Result<(), &'static str> {
        if transaction_id == 0 {
            return Err("transaction ID must be nonzero");
        }
        let mut state = self.lock();
        let scene = state.scenes.get_mut(&context.session()).ok_or("session does not exist")?;
        if scene.pending.insert((context, transaction_id), Vec::new()).is_some() {
            return Err("transaction already exists");
        }
        Ok(())
    }

    pub fn transaction_context(
        &self,
        session: SessionIdentity,
        transaction_id: u64,
    ) -> Result<ContextIdentity, &'static str> {
        let state = self.lock();
        let scene = state.scenes.get(&session).ok_or("session does not exist")?;
        let mut matches = scene
            .pending
            .keys()
            .filter_map(|(context, candidate)| (*candidate == transaction_id).then_some(*context));
        let context = matches.next().ok_or("transaction does not exist")?;
        if matches.next().is_some() {
            return Err("transaction ID is ambiguous within the session");
        }
        Ok(context)
    }

    pub fn queue_node_create(
        &self,
        context: ContextIdentity,
        transaction_id: u64,
        node: SceneNode,
    ) -> Result<(), &'static str> {
        self.queue_mutation(context, transaction_id, NodeMutation::Create(node))
    }

    pub fn queue_node_update(
        &self,
        context: ContextIdentity,
        transaction_id: u64,
        node: SceneNode,
    ) -> Result<(), &'static str> {
        self.queue_mutation(context, transaction_id, NodeMutation::Update(node))
    }

    pub fn queue_node_delete(
        &self,
        context: ContextIdentity,
        transaction_id: u64,
        node: NodeIdentity,
    ) -> Result<(), &'static str> {
        self.queue_mutation(context, transaction_id, NodeMutation::Delete(node))
    }

    pub fn abort_transaction(&self, context: ContextIdentity, transaction_id: u64) -> bool {
        self.lock()
            .scenes
            .get_mut(&context.session())
            .and_then(|scene| scene.pending.remove(&(context, transaction_id)))
            .is_some()
    }

    pub fn commit_transaction(
        &self,
        context: ContextIdentity,
        transaction_id: u64,
        expected_target: TargetGeneration,
        expected_revision: Option<SceneRevision>,
    ) -> Result<SceneRevision, CommitRejection> {
        let mut state = self.lock();
        state.invalidate_topology();
        let session = context.session();
        let mutations = state
            .scenes
            .get(&session)
            .and_then(|scene| scene.pending.get(&(context, transaction_id)))
            .cloned()
            .ok_or(CommitRejection::Failed("transaction does not exist"))?;
        {
            let scene = state.scenes.get(&session).unwrap();
            if scene.target_generation != expected_target {
                return Err(CommitRejection::StaleTarget);
            }
            if expected_revision.is_some_and(|revision| revision != scene.revision) {
                return Err(CommitRejection::StaleRevision);
            }
        }
        let mut candidate = state.scenes.get(&session).unwrap().nodes.clone();
        for mutation in mutations {
            match mutation {
                NodeMutation::Create(node) => {
                    self.0.target.validate_node(&node).map_err(CommitRejection::Failed)?;
                    let identity = context
                        .node(node.node_id)
                        .map_err(|_| CommitRejection::Failed("invalid node ID"))?;
                    if node.owning_context_id != context.context_id()
                        || candidate.contains_key(&identity)
                    {
                        return Err(CommitRejection::Failed("duplicate or misowned node"));
                    }
                    let surface_identity = context
                        .session()
                        .context(node.surface_context_id)
                        .map_err(|_| CommitRejection::Failed("invalid surface context"))?
                        .surface(node.surface_id)
                        .map_err(|_| CommitRejection::Failed("invalid surface ID"))?;
                    if !state.surfaces.contains_key(&surface_identity) {
                        return Err(CommitRejection::Failed("node references a missing surface"));
                    }
                    candidate.insert(identity, node);
                },
                NodeMutation::Update(node) => {
                    self.0.target.validate_node(&node).map_err(CommitRejection::Failed)?;
                    let identity = context
                        .node(node.node_id)
                        .map_err(|_| CommitRejection::Failed("invalid node ID"))?;
                    if node.owning_context_id != context.context_id()
                        || !candidate.contains_key(&identity)
                    {
                        return Err(CommitRejection::Failed("missing or misowned node"));
                    }
                    candidate.insert(identity, node);
                },
                NodeMutation::Delete(identity) => {
                    if identity.context() != context || candidate.remove(&identity).is_none() {
                        return Err(CommitRejection::Failed("missing or misowned node"));
                    }
                },
            }
        }
        let scene = state.scenes.get_mut(&session).unwrap();
        scene.revision = scene
            .revision
            .advance()
            .map_err(|_| CommitRejection::Failed("scene revision exhausted"))?;
        scene.nodes = candidate;
        scene.pending.remove(&(context, transaction_id));
        let revision = scene.revision;
        self.0.changed.notify_all();
        Ok(revision)
    }

    /// Captures owner-scoped reconciliation metadata under one scene lock.
    ///
    /// # Errors
    /// Returns an error for an absent session or exhausted status revision.
    pub fn session_status(
        &self,
        session: SessionIdentity,
        mut contexts: Vec<vivid_protocol::session_status::Summary>,
        resume_generation: u64,
        input_disabled: bool,
    ) -> Result<vivid_protocol::session_status::Page, &'static str> {
        use vivid_protocol::session_status::{Kind, Page, Summary};
        let mut state = self.lock();
        let mut usage = [0_u64; 3];
        for (identity, surface) in &state.surfaces {
            if identity.context().session() != session {
                continue;
            }
            usage[0] += 1;
            contexts.push(Summary {
                kind: Kind::Surface,
                context_id: identity.context().context_id(),
                surface_id: identity.surface_id(),
                object_id: 0,
                revision: surface.revision.get(),
                generation: surface.generation.get(),
                state: surface.lifecycle,
                detail: 0,
            });
            for (slot, track) in &surface.active_slots {
                contexts.push(Summary {
                    kind: Kind::Slot,
                    context_id: identity.context().context_id(),
                    surface_id: identity.surface_id(),
                    object_id: *slot,
                    revision: surface.revision.get(),
                    generation: surface.generation.get(),
                    state: 0,
                    detail: *track,
                });
            }
        }
        for (identity, track) in &state.tracks {
            if identity.surface().context().session() != session {
                continue;
            }
            usage[1] += 1;
            contexts.push(Summary {
                kind: Kind::Track,
                context_id: identity.surface().context().context_id(),
                surface_id: identity.surface().surface_id(),
                object_id: identity.track_id(),
                revision: track.state.revision.get(),
                generation: track.state.channel_generation.get(),
                state: track.lifecycle,
                detail: track.state.milestones,
            });
        }
        contexts.sort_unstable();
        let scene = state.scenes.get_mut(&session).ok_or("session scene is absent")?;
        usage[2] = u64::try_from(scene.nodes.len()).map_err(|_| "scene node count overflow")?;
        let mut page = Page {
            session_revision: scene.status_revision.get(),
            scene_revision: scene.revision.get(),
            target_generation: scene.target_generation.get(),
            establishment_state: 1,
            resume_generation,
            input_disabled,
            entries: contexts,
            cursor: None,
            usage,
        };
        page.session_revision = scene
            .status_revision
            .observe(&page)
            .map_err(|_| "session status revision exhausted")?;
        Ok(page)
    }

    /// Returns the retained session's reconciliation revision.
    pub fn status_revision(&self, session: SessionIdentity) -> Option<u64> {
        self.lock().scenes.get(&session).map(|scene| scene.status_revision.get())
    }
    /// Checks revision capacity before accepting a control mutation.
    ///
    /// # Errors
    /// Returns an error for an absent session or exhausted status revision.
    pub fn check_status_revision(&self, session: SessionIdentity) -> Result<(), &'static str> {
        self.lock()
            .scenes
            .get(&session)
            .ok_or("session scene is absent")?
            .status_revision
            .check_advance()
            .map_err(|_| "session status revision exhausted")
    }
    /// Advances the revision after a successful control mutation.
    ///
    /// # Errors
    /// Returns an error for an absent session or exhausted status revision.
    pub fn advance_status_revision(&self, session: SessionIdentity) -> Result<(), &'static str> {
        self.lock()
            .scenes
            .get_mut(&session)
            .ok_or("session scene is absent")?
            .status_revision
            .advance()
            .map_err(|_| "session status revision exhausted")
    }
    /// Restores a confirmed welcome revision without moving backward.
    ///
    /// # Errors
    /// Returns an error for an absent session, zero or older revision.
    pub fn restore_status_revision(
        &self,
        session: SessionIdentity,
        value: u64,
    ) -> Result<(), &'static str> {
        let mut state = self.lock();
        let scene = state.scenes.get_mut(&session).ok_or("session scene is absent")?;
        if value < scene.status_revision.get() {
            return Err("session status revision moved backward");
        }
        scene.status_revision = vivid_protocol::session_status::Revision::new(value)
            .map_err(|_| "invalid session status revision")?;
        Ok(())
    }

    /// The session's current scene revision.
    pub fn scene_revision(&self, session: SessionIdentity) -> u64 {
        self.lock().scenes.get(&session).map(|scene| scene.revision.get()).unwrap_or(0)
    }

    pub fn scene_status(&self, session: SessionIdentity, maximum_nodes: usize) -> SceneStatus {
        let state = self.lock();
        let Some(scene) = state.scenes.get(&session) else {
            return SceneStatus {
                session,
                revision: SceneRevision::ZERO,
                target_generation: TargetGeneration::ZERO,
                nodes: Vec::new(),
            };
        };
        SceneStatus {
            session,
            revision: scene.revision,
            target_generation: scene.target_generation,
            nodes: scene
                .nodes
                .iter()
                .take(maximum_nodes)
                .map(|(identity, node)| SceneNodeStatus { identity: *identity, node: node.clone() })
                .collect(),
        }
    }

    pub fn snapshot(&self) -> RenderSnapshot {
        let mut state = self.lock();
        if let Some(items) = state.render_cache.clone() {
            return RenderSnapshot {
                topology_revision: state.topology_revision,
                content_revision: state.content_revision,
                capture_revision: state.capture_revision,
                items,
            };
        }
        self.0.snapshot_rebuilds.fetch_add(1, Ordering::Relaxed);
        let mut items = Vec::new();
        for (session_identity, scene) in &state.scenes {
            for node in scene.nodes.values().filter(|node| node.visible) {
                let Some(placement) = self.0.target.placement(node) else {
                    continue;
                };
                let NodePlacement { width, height, text_layer, text_anchored, .. } = placement;
                let (mut x, mut y) = (placement.x, placement.y);
                let mut clip = self.0.target.clip(node);
                if text_anchored {
                    let Some(anchor_identity) = node_anchor_identity(*session_identity, node)
                    else {
                        continue;
                    };
                    let Some(anchor) = state.anchors.get(&anchor_identity) else {
                        continue;
                    };
                    if anchor.alternate != state.alternate_screen {
                        continue;
                    }
                    let Some(anchor_x) = fixed_cells_i64(anchor.column) else {
                        continue;
                    };
                    let anchor_y = i64::from(anchor.line) << 32;
                    let Some(positioned_x) = x.checked_add(anchor_x) else {
                        continue;
                    };
                    let Some(positioned_y) = y.checked_add(anchor_y) else {
                        continue;
                    };
                    x = positioned_x;
                    y = positioned_y;
                    if let Some(value) = clip.as_mut() {
                        let Some(positioned_x) = value.x.checked_add(anchor_x) else {
                            continue;
                        };
                        let Some(positioned_y) = value.y.checked_add(anchor_y) else {
                            continue;
                        };
                        value.x = positioned_x;
                        value.y = positioned_y;
                    }
                }
                let context = session_identity.context(node.surface_context_id).ok();
                let Some(surface_key) = context.and_then(|context| {
                    context
                        .surface(node.surface_id)
                        .ok()
                        .filter(|key| state.surfaces.contains_key(key))
                }) else {
                    continue;
                };
                let surface = &state.surfaces[&surface_key];
                let selected =
                    [SLOT_PRIMARY_VIDEO, SLOT_RASTER, SLOT_POSTER].into_iter().find_map(|slot| {
                        let track_id = *surface.active_slots.get(&slot)?;
                        let key = surface_key.track(track_id).ok()?;
                        let track = state.tracks.get(&key)?;
                        (track.lifecycle == 1)
                            .then_some(track.frame.as_ref().map(|frame| (key, track, frame)))
                            .flatten()
                    });
                let Some((track_key, track, frame)) = selected else {
                    continue;
                };
                items.push(RenderItem {
                    binding: Some(PresentationBinding {
                        track_instance: Arc::clone(&track.instance),
                        surface_revision: surface.revision,
                        target_generation: scene.target_generation,
                        media_epoch: track.state.media_epoch,
                    }),
                    track_key,
                    surface_key,
                    surface_generation: surface.generation,
                    channel_generation: track.state.channel_generation,
                    x,
                    y,
                    width,
                    height,
                    text_anchored,
                    text_layer,
                    fit: node.fit,
                    linear_sampling: node.linear_sampling,
                    z_index: node.z_index,
                    clip,
                    frame: frame.clone(),
                    capture_policy: surface.definition.policy,
                });
            }
        }
        for poster in &state.retained_posters {
            let Some(anchor) = state.anchors.get(&poster.anchor) else {
                continue;
            };
            if anchor.alternate != state.alternate_screen {
                continue;
            }
            let Some(anchor_x) = fixed_cells_i64(anchor.column) else {
                continue;
            };
            let anchor_y = i64::from(anchor.line) << 32;
            let Some(x) = poster.x.checked_add(anchor_x) else {
                continue;
            };
            let Some(y) = poster.y.checked_add(anchor_y) else {
                continue;
            };
            let clip = match poster.clip {
                Some(mut clip) => {
                    let Some(x) = clip.x.checked_add(anchor_x) else {
                        continue;
                    };
                    let Some(y) = clip.y.checked_add(anchor_y) else {
                        continue;
                    };
                    clip.x = x;
                    clip.y = y;
                    Some(clip)
                },
                None => None,
            };
            items.push(RenderItem {
                binding: None,
                track_key: poster.track_key,
                surface_key: poster.track_key.surface(),
                surface_generation: poster.surface_generation,
                channel_generation: poster.channel_generation,
                x,
                y,
                width: poster.width,
                height: poster.height,
                text_anchored: true,
                text_layer: poster.text_layer,
                fit: poster.fit,
                linear_sampling: poster.linear_sampling,
                z_index: poster.z_index,
                clip,
                frame: poster.frame.clone(),
                capture_policy: poster.capture_policy,
            });
        }
        items.sort_by_key(|item| (item.text_layer, item.z_index));
        let items = Arc::new(items);
        state.render_cache = Some(items.clone());
        RenderSnapshot {
            topology_revision: state.topology_revision,
            content_revision: state.content_revision,
            capture_revision: state.capture_revision,
            items,
        }
    }

    /// Record the snapshot frame submitted to the media queue.
    pub(crate) fn mark_presented(&self, item: &RenderItem) -> Result<(), PresentationRejection> {
        let Some(binding) = &item.binding else {
            // A retained poster can outlive the track whose pixels it holds.
            return Ok(());
        };
        let mut state = self.lock();
        let stale_surface = PresentationRejection::Superseded("stale surface mapping");
        let surface = state.surfaces.get(&item.surface_key).ok_or(stale_surface)?;
        if surface.generation != item.surface_generation
            || surface.revision != binding.surface_revision
            || state.target_generation != binding.target_generation
        {
            return Err(stale_surface);
        }
        let stale_track = PresentationRejection::Superseded("stale frame presentation");
        let track = state.tracks.get_mut(&item.track_key).ok_or(stale_track)?;
        if !Arc::ptr_eq(&track.instance, &binding.track_instance)
            || track.state.channel_generation != item.channel_generation
            || track.state.media_epoch != binding.media_epoch
            || track.lifecycle != 1
            || track.last_decoded_pts_us.is_none()
        {
            return Err(stale_track);
        }
        // A normally closed channel may still have its final picture in flight.
        let latest = track.frame.as_ref().ok_or(stale_track)?;
        if track.state.milestones & MILESTONE_CHANNEL_DETACHED != 0
            && !Arc::ptr_eq(latest, &item.frame)
        {
            return Err(stale_track);
        }

        let receipt = track
            .last_presentation_id
            .checked_add(1)
            .ok_or(PresentationRejection::Failed("presentation ID exhausted"))?;
        let revision = track
            .state
            .revision
            .advance()
            .map_err(|_| PresentationRejection::Failed("track revision exhausted"))?;
        track.last_presented_pts_us = Some(item.frame.pts_us);
        track.last_presentation_id = receipt;
        track.state.milestones |= MILESTONE_PRESENTED;
        track.state.revision = revision;
        self.0.changed.notify_all();
        Ok(())
    }

    pub fn evaluate_track_wait(
        &self,
        identity: TrackIdentity,
        generation: ChannelGeneration,
        condition: u64,
        value: Option<u64>,
    ) -> TrackWaitEvaluation {
        let state = self.lock();
        let Some(track) = state.tracks.get(&identity) else {
            return TrackWaitEvaluation::NotFound;
        };
        if track.state.channel_generation != generation {
            return TrackWaitEvaluation::StaleGeneration;
        }
        if track.lifecycle == 6 && condition != 9 {
            return TrackWaitEvaluation::Lost;
        }
        if matches!(condition, 3 | 4)
            && !state.scenes.get(&identity.surface().context().session()).is_some_and(|scene| {
                scene.nodes.values().any(|node| {
                    node.visible
                        && node.surface_context_id == identity.surface().context().context_id()
                        && node.surface_id == identity.surface().surface_id()
                })
            })
        {
            return TrackWaitEvaluation::NotVisible;
        }
        let observed = match condition {
            1 => track.state.revision.get(),
            2 => track.state.milestones,
            3 => track.last_presentation_id,
            4 => track.last_presented_pts_us.and_then(|pts| u64::try_from(pts).ok()).unwrap_or(0),
            5 => u64::from(track.state.milestones & MILESTONE_CLOCK_STARTED != 0),
            6 => u64::from(track.state.milestones & MILESTONE_BUFFERED_ENDED != 0),
            7 => u64::from(track.state.milestones & MILESTONE_CHANNEL_ACCEPTED != 0),
            8 => u64::from(track.state.milestones & MILESTONE_CHANNEL_DETACHED != 0),
            9 => u64::from(track.state.milestones & MILESTONE_TRACK_LOST != 0),
            _ => return TrackWaitEvaluation::Pending,
        };
        let satisfied = match condition {
            1 | 3 | 4 => value.is_some_and(|minimum| observed > minimum),
            2 => value.is_some_and(|mask| observed & mask == mask),
            5..=9 => observed == 1,
            _ => false,
        };
        if satisfied {
            TrackWaitEvaluation::Satisfied(TrackWaitSatisfied {
                revision: track.state.revision,
                channel_generation: track.state.channel_generation,
                observed_value: observed,
            })
        } else {
            TrackWaitEvaluation::Pending
        }
    }

    pub fn session_ids(&self) -> Vec<SessionIdentity> {
        let state = self.lock();
        let mut sessions = state
            .scenes
            .keys()
            .filter(|session| !state.detached_sessions.contains(session))
            .copied()
            .collect::<Vec<_>>();
        sessions.sort();
        sessions
    }

    fn queue_mutation(
        &self,
        context: ContextIdentity,
        transaction_id: u64,
        mutation: NodeMutation,
    ) -> Result<(), &'static str> {
        let mut state = self.lock();
        state
            .scenes
            .get_mut(&context.session())
            .and_then(|scene| scene.pending.get_mut(&(context, transaction_id)))
            .ok_or("transaction does not exist")?
            .push(mutation);
        Ok(())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.0.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

fn node_anchor_identity(session: SessionIdentity, node: &SceneNode) -> Option<AnchorIdentity> {
    (node.geometry.iter().find(|entry| entry.0 == 0)?.1.as_u64()? == 2).then_some(())?;
    let context_id = node.geometry.iter().find(|entry| entry.0 == 6)?.1.as_u64()?;
    let anchor_id = node.geometry.iter().find(|entry| entry.0 == 7)?.1.as_u64()?;
    session.context(context_id).ok()?.anchor(anchor_id).ok()
}

fn retained_poster(
    target: &dyn PresentationTarget,
    state: &State,
    session: SessionIdentity,
    node: &SceneNode,
) -> Option<(RetainedPoster, u64)> {
    if !node.visible {
        return None;
    }
    let placement = target.placement(node)?;
    let NodePlacement { x, y, width, height, text_layer, text_anchored } = placement;
    if !text_anchored {
        return None;
    }
    let anchor = node_anchor_identity(session, node)?;
    state.anchors.get(&anchor)?;
    let surface_key =
        session.context(node.surface_context_id).ok()?.surface(node.surface_id).ok()?;
    let surface = state.surfaces.get(&surface_key)?;
    if surface.definition.policy & vivid_protocol::surface::POLICY_DENY_POSTER_RETENTION != 0 {
        return None;
    }
    let (track_key, track, frame) =
        [SLOT_PRIMARY_VIDEO, SLOT_RASTER, SLOT_POSTER].into_iter().find_map(|slot| {
            let track_id = *surface.active_slots.get(&slot)?;
            let track_key = surface_key.track(track_id).ok()?;
            let track = state.tracks.get(&track_key)?;
            (track.lifecycle == 1)
                .then_some(track.frame.as_ref().map(|frame| (track_key, track, frame)))
                .flatten()
        })?;
    let pixels = u64::from(frame.width).checked_mul(u64::from(frame.height))?;
    Some((
        RetainedPoster {
            anchor,
            track_key,
            surface_generation: surface.generation,
            channel_generation: track.state.channel_generation,
            x,
            y,
            width,
            height,
            text_layer,
            fit: node.fit,
            linear_sampling: node.linear_sampling,
            z_index: node.z_index,
            clip: target.clip(node),
            frame: frame.clone(),
            capture_policy: surface.definition.policy,
        },
        pixels,
    ))
}

fn fixed_cells_i64(cells: usize) -> Option<i64> {
    i64::try_from(cells).ok()?.checked_shl(32)
}

fn remove_anchors(state: &mut State, removed: &[AnchorIdentity]) {
    if removed.is_empty() {
        return;
    }
    let removed = removed.iter().copied().collect::<HashSet<_>>();
    for identity in &removed {
        state.anchors.remove(identity);
        state.gone_anchors.insert(*identity);
    }
    for (session, scene) in &mut state.scenes {
        scene.nodes.retain(|_, node| {
            node_anchor_identity(*session, node).is_none_or(|anchor| !removed.contains(&anchor))
        });
    }
    state.retained_posters.retain(|poster| !removed.contains(&poster.anchor));
    gc_detached_sessions(state);
}

fn gc_detached_sessions(state: &mut State) {
    let detached = state.detached_sessions.iter().copied().collect::<Vec<_>>();
    for session in detached {
        let has_posters = state
            .retained_posters
            .iter()
            .any(|poster| poster.anchor.context().session() == session);
        if !has_posters {
            state.detached_sessions.remove(&session);
            state.anchors.retain(|identity, _| identity.context().session() != session);
            state.gone_anchors.retain(|identity| identity.context().session() != session);
        }
    }
}

fn surface_status(identity: SurfaceIdentity, surface: &Surface) -> SurfaceStatus {
    SurfaceStatus {
        identity,
        revision: surface.revision,
        generation: surface.generation,
        definition: surface.definition.clone(),
        active_slots: surface.active_slots.clone(),
        lifecycle: surface.lifecycle,
    }
}

fn track_status(identity: TrackIdentity, track: &Track) -> TrackStatus {
    TrackStatus {
        playback_position_pts_us: None,
        playback_paused: None,
        identity,
        configuration: track.configuration.clone(),
        state: track.state.clone(),
        lifecycle: track.lifecycle,
        last_decoded_pts_us: track.last_decoded_pts_us,
        last_presented_pts_us: track.last_presented_pts_us,
        last_presentation_id: track.last_presentation_id,
        last_media_record_sequence: track.last_media_record_sequence,
        maximum_channel_bytes: track.maximum_channel_bytes,
        maximum_channel_records: track.maximum_channel_records,
        metrics: track.metrics,
        audio_gain: track.audio_gain,
    }
}

pub fn track_kind_name(configuration: &TrackConfiguration) -> &'static str {
    match configuration.kind {
        KindConfiguration::Video(_) => "video",
        KindConfiguration::Audio(_) => "audio",
        KindConfiguration::Raster(_) => "raster",
        KindConfiguration::EncodedImage(_) => "encoded-image",
        KindConfiguration::VectorScene(_) => "vector",
        _ => "unknown",
    }
}

// Debug omits user content and native resources, and never acquires application locks.
impl std::fmt::Debug for SceneStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SceneStatus").finish_non_exhaustive()
    }
}

// Debug omits user content and native resources, and never acquires application locks.
impl std::fmt::Debug for SharedScene {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SharedScene").finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vivid_protocol::identity::PresenterInstanceId;
    use vivid_protocol::messages::LaneClass;
    use vivid_protocol::surface::{CoordinateModel, SurfaceDescriptor, SurfaceRole};
    use vivid_protocol::track::{AudioConfiguration, RasterConfiguration, VideoConfiguration};

    fn session(presenter: u8, id: u64) -> SessionIdentity {
        SessionIdentity::new(PresenterInstanceId([presenter; 16]), id).unwrap()
    }

    fn definition(context_id: u64, surface_id: u64) -> SurfaceDefinition {
        SurfaceDefinition {
            context_id,
            surface_id,
            semantic_profile: vivid_protocol::registry::TERMINAL_CONTENT.into(),
            coordinate_model: CoordinateModel::TerminalContentCells,
            logical_width: 10,
            logical_height: 10,
            scale_numerator: 1,
            scale_denominator: 1,
            rotation: 0,
            descriptor: SurfaceDescriptor {
                role: SurfaceRole::Figure,
                title: String::new(),
                semantic_content_revision: 0,
                semantic_availability: 0,
                locator_hint: String::new(),
            },
            policy: 0,
            profile_parameters: vec![],
        }
    }

    #[test]
    fn unchanged_snapshots_share_the_cached_render_list() {
        let scene = SharedScene::for_test();
        let first = scene.snapshot();
        let second = scene.snapshot();
        assert!(Arc::ptr_eq(&first.items, &second.items));
        assert_eq!(scene.optimization_metrics().snapshot_rebuilds, 1);

        scene.register_session(session(9, 1), TargetGeneration::ONE).unwrap();
        let changed = scene.snapshot();
        assert!(!Arc::ptr_eq(&second.items, &changed.items));
        assert!(changed.topology_revision > second.topology_revision);
        assert_eq!(scene.optimization_metrics().snapshot_rebuilds, 2);
    }

    #[test]
    fn reused_local_ids_are_isolated_by_complete_owner() {
        let scene = SharedScene::for_test();
        let first = session(1, 1);
        let second = session(1, 2);
        scene.register_session(first, TargetGeneration::ONE).unwrap();
        scene.register_session(second, TargetGeneration::ONE).unwrap();
        let first_surface = first.context(1).unwrap().surface(1).unwrap();
        let second_surface = second.context(1).unwrap().surface(1).unwrap();
        scene.create_surface(first_surface, definition(1, 1)).unwrap();
        scene.create_surface(second_surface, definition(1, 1)).unwrap();
        scene.destroy_surface(first_surface).unwrap();
        assert!(scene.surface_status(first_surface).is_none());
        assert!(scene.surface_status(second_surface).is_some());
    }

    #[test]
    fn latency_recovery_metrics_are_isolated_for_reused_track_ids() {
        let scene = SharedScene::for_test();
        let first = session(2, 1);
        let second = session(2, 2);
        scene.register_session(first, TargetGeneration::ONE).unwrap();
        scene.register_session(second, TargetGeneration::ONE).unwrap();
        let first_surface = first.context(1).unwrap().surface(1).unwrap();
        let second_surface = second.context(1).unwrap().surface(1).unwrap();
        scene.create_surface(first_surface, definition(1, 1)).unwrap();
        scene.create_surface(second_surface, definition(1, 1)).unwrap();
        let configuration = |track_id| TrackConfiguration {
            direction: Default::default(),
            context_id: 1,
            surface_id: 1,
            track_id,
            slot: SLOT_RASTER,
            mode: TrackMode::Live,
            lane: LaneClass::Bulk,
            maximum_record_body: 128,
            maximum_rate_millihertz: 1_000,
            maximum_encoded_bits_per_second: 8_192,
            maximum_records_per_second: 1,
            maximum_inflight_body_bytes: 1_024,
            kind: KindConfiguration::Raster(RasterConfiguration {
                width: 1,
                height: 1,
                alpha_mode: ALPHA_STRAIGHT,
                delta_enabled: false,
                maximum_delta_operations: 1,
                zstd_enabled: false,
            }),
            target_latency_us: 0,
            maximum_latency_us: 100_000,
            retained_pixel_charge: 1,
        };
        let first_track = first_surface.track(7).unwrap();
        let second_track = second_surface.track(7).unwrap();
        scene.create_track(first_track, configuration(7)).unwrap();
        scene.create_track(second_track, configuration(7)).unwrap();

        scene.record_late_video_discard(first_track, 3, true).unwrap();
        scene.record_audio_rebase(first_track).unwrap();

        assert_eq!(
            scene.track_status(first_track).unwrap().metrics,
            TrackMetrics {
                discarded_late_frames: 3,
                latency_keyframe_requests: 1,
                audio_rebases: 1,
                ..TrackMetrics::default()
            }
        );
        assert_eq!(scene.track_status(second_track).unwrap().metrics, TrackMetrics::default());
    }

    #[test]
    fn audio_gain_is_isolated_for_reused_track_ids() {
        let scene = SharedScene::for_test();
        let first = session(7, 1);
        let second = session(7, 2);
        scene.register_session(first, TargetGeneration::ONE).unwrap();
        scene.register_session(second, TargetGeneration::ONE).unwrap();
        let first_surface = first.context(1).unwrap().surface(1).unwrap();
        let second_surface = second.context(1).unwrap().surface(1).unwrap();
        scene.create_surface(first_surface, definition(1, 1)).unwrap();
        scene.create_surface(second_surface, definition(1, 1)).unwrap();
        let configuration = |track_id| TrackConfiguration {
            direction: Default::default(),
            context_id: 1,
            surface_id: 1,
            track_id,
            slot: SLOT_AUDIO,
            mode: TrackMode::Timed,
            lane: LaneClass::Realtime,
            maximum_record_body: 4_096,
            maximum_rate_millihertz: 50_000,
            maximum_encoded_bits_per_second: 128_000,
            maximum_records_per_second: 100,
            maximum_inflight_body_bytes: 1 << 20,
            kind: KindConfiguration::Audio(AudioConfiguration {
                codec: "pcm_s16le".into(),
                packetization: "pcm-packet-v1".into(),
                extradata: Vec::new(),
                sample_rate: 48_000,
                channels: 2,
                channel_mask: 3,
                maximum_access_unit_bytes: 4_048,
                codec_string: None,
            }),
            target_latency_us: 0,
            maximum_latency_us: 100_000,
            retained_pixel_charge: 0,
        };
        let first_track = first_surface.track(9).unwrap();
        let second_track = second_surface.track(9).unwrap();
        scene.create_track(first_track, configuration(9)).unwrap();
        scene.create_track(second_track, configuration(9)).unwrap();

        scene.set_audio_gain(first_track, AudioGain::from_percent(35).unwrap()).unwrap();

        assert_eq!(
            scene.track_status(first_track).unwrap().audio_gain,
            AudioGain::from_percent(35).unwrap()
        );
        assert_eq!(scene.track_status(second_track).unwrap().audio_gain, AudioGain::UNITY);
    }

    #[test]
    fn loss_from_a_retired_generation_cannot_destroy_its_replacement_or_another_owner() {
        let scene = SharedScene::for_test();
        let first = session(8, 1);
        let second = session(8, 2);
        scene.register_session(first, TargetGeneration::ONE).unwrap();
        scene.register_session(second, TargetGeneration::ONE).unwrap();
        let first_surface = first.context(1).unwrap().surface(1).unwrap();
        let second_surface = second.context(1).unwrap().surface(1).unwrap();
        scene.create_surface(first_surface, definition(1, 1)).unwrap();
        scene.create_surface(second_surface, definition(1, 1)).unwrap();
        let configuration = |track_id| TrackConfiguration {
            direction: Default::default(),
            context_id: 1,
            surface_id: 1,
            track_id,
            slot: SLOT_RASTER,
            mode: TrackMode::Live,
            lane: LaneClass::Bulk,
            maximum_record_body: 128,
            maximum_rate_millihertz: 1_000,
            maximum_encoded_bits_per_second: 8_192,
            maximum_records_per_second: 1,
            maximum_inflight_body_bytes: 1_024,
            kind: KindConfiguration::Raster(RasterConfiguration {
                width: 1,
                height: 1,
                alpha_mode: ALPHA_STRAIGHT,
                delta_enabled: false,
                maximum_delta_operations: 1,
                zstd_enabled: false,
            }),
            target_latency_us: 0,
            maximum_latency_us: 100_000,
            retained_pixel_charge: 1,
        };
        // Both owners deliberately reuse the same context, surface, and track IDs.
        let first_track = first_surface.track(9).unwrap();
        let second_track = second_surface.track(9).unwrap();
        scene.create_track(first_track, configuration(9)).unwrap();
        scene.create_track(second_track, configuration(9)).unwrap();
        scene.accept_channel(first_track, ChannelGeneration::ONE, 1_024, 8).unwrap();
        scene.accept_channel(second_track, ChannelGeneration::ONE, 1_024, 8).unwrap();
        let second_before = scene.track_status(second_track).unwrap();

        scene.advance_channel(first_track).unwrap();
        assert!(
            scene.lose_track(first_track, ChannelGeneration::ONE).unwrap().is_none(),
            "late loss from generation one destroyed generation two"
        );
        let first_status = scene.track_status(first_track).unwrap();
        assert_eq!(first_status.lifecycle, 1);
        assert_eq!(first_status.state.channel_generation, ChannelGeneration::new(2));

        let second_after = scene.track_status(second_track).unwrap();
        assert_eq!(second_after.lifecycle, second_before.lifecycle);
        assert_eq!(second_after.state.revision, second_before.state.revision);
        assert_eq!(second_after.state.channel_generation, second_before.state.channel_generation);
        assert_eq!(second_after.state.milestones, second_before.state.milestones);
        scene.mark_output_ready(second_track, ChannelGeneration::ONE).unwrap();
        assert_ne!(
            scene.track_status(second_track).unwrap().state.milestones & MILESTONE_OUTPUT_READY,
            0,
            "the unrelated owner could not make its next valid update"
        );
    }

    #[test]
    fn target_generation_advances_for_live_and_late_sessions() {
        let scene = SharedScene::for_test();
        let first = session(1, 1);
        let second = session(1, 2);
        let late = session(1, 3);
        scene.register_session(first, TargetGeneration::ONE).unwrap();
        scene.register_session(second, TargetGeneration::ONE).unwrap();

        let resized = TargetGeneration::new(2);
        scene.advance_target_generation(resized);
        assert_eq!(scene.scene_status(first, 0).target_generation, resized);
        assert_eq!(scene.scene_status(second, 0).target_generation, resized);

        scene.register_session(late, TargetGeneration::ONE).unwrap();
        assert_eq!(scene.scene_status(late, 0).target_generation, resized);
        scene.advance_target_generation(resized);
        assert_eq!(scene.scene_status(late, 0).target_generation, resized);
    }

    #[test]
    fn scene_commit_is_atomic_on_a_missing_surface() {
        let scene = SharedScene::for_test();
        let session = session(1, 1);
        let context = session.context(1).unwrap();
        scene.register_session(session, TargetGeneration::ONE).unwrap();
        scene.begin_transaction(context, 1).unwrap();
        scene
            .queue_node_create(
                context,
                1,
                SceneNode {
                    owning_context_id: 1,
                    node_id: 1,
                    surface_context_id: 1,
                    surface_id: 9,
                    geometry: vec![
                        (0, Value::Unsigned(1)),
                        (1, Value::Unsigned(0)),
                        (2, Value::Unsigned(0)),
                        (3, Value::Unsigned(1_u64 << 32)),
                        (4, Value::Unsigned(1_u64 << 32)),
                        (5, Value::Unsigned(1)),
                    ],
                    fit: vivid_protocol::scene::Fit::Contain,
                    linear_sampling: true,
                    z_index: 0,
                    visible: true,
                    opacity: u16::MAX,
                    clip: None,
                },
            )
            .unwrap();
        assert!(
            scene
                .commit_transaction(context, 1, TargetGeneration::ONE, Some(SceneRevision::ZERO))
                .is_err()
        );
        assert_eq!(scene.scene_status(session, 10).revision, SceneRevision::ZERO);
    }

    /// Retiring a replaced track leaves the surface untouched, so it must not move the revision
    /// the producer is holding: the producer names that revision in its next surface update, and
    /// a silent advance rejects the update it makes on the following resize.
    #[test]
    fn destroying_a_track_moves_the_surface_revision_only_when_it_vacates_a_slot() {
        let scene = SharedScene::for_test();
        let session = session(4, 1);
        let context = session.context(1).unwrap();
        let surface_identity = context.surface(1).unwrap();
        scene.register_session(session, TargetGeneration::ONE).unwrap();
        scene.create_surface(surface_identity, definition(1, 1)).unwrap();
        let raster = |track_id: u64| TrackConfiguration {
            direction: Default::default(),
            context_id: 1,
            surface_id: 1,
            track_id,
            slot: SLOT_RASTER,
            mode: TrackMode::Live,
            lane: LaneClass::Bulk,
            maximum_record_body: 128,
            maximum_rate_millihertz: 1_000,
            maximum_encoded_bits_per_second: 8_192,
            maximum_records_per_second: 1,
            maximum_inflight_body_bytes: 1_024,
            kind: KindConfiguration::Raster(RasterConfiguration {
                width: 1,
                height: 1,
                alpha_mode: ALPHA_STRAIGHT,
                delta_enabled: false,
                maximum_delta_operations: 1,
                zstd_enabled: false,
            }),
            target_latency_us: 0,
            maximum_latency_us: 1_000_000,
            retained_pixel_charge: 1,
        };
        let ready = |track_id: u64| {
            let identity = surface_identity.track(track_id).unwrap();
            scene.create_track(identity, raster(track_id)).unwrap();
            scene.accept_channel(identity, ChannelGeneration::ONE, 1_024, 8).unwrap();
            scene.mark_output_ready(identity, ChannelGeneration::ONE).unwrap();
            identity
        };
        let retired = ready(1);
        let replacement = ready(2);

        // The replacement takes the slot, exactly as a settled resize does.
        scene
            .activate_tracks(
                surface_identity,
                SurfaceRevision::ONE,
                &[(SLOT_RASTER, 1, ChannelGeneration::ONE, MILESTONE_OUTPUT_READY)],
            )
            .unwrap();
        scene
            .activate_tracks(
                surface_identity,
                SurfaceRevision::new(2),
                &[(SLOT_RASTER, 2, ChannelGeneration::ONE, MILESTONE_OUTPUT_READY)],
            )
            .unwrap();
        let after_activation = scene.surface_status(surface_identity).unwrap().revision;

        scene.destroy_track(retired).unwrap();
        assert_eq!(
            scene.surface_status(surface_identity).unwrap().revision,
            after_activation,
            "retiring a track that held no slot changed the surface revision"
        );

        // Destroying the track that does hold the slot is a real surface mutation.
        scene.destroy_track(replacement).unwrap();
        assert_eq!(
            scene.surface_status(surface_identity).unwrap().revision,
            after_activation.advance().unwrap()
        );
    }

    fn timed_video_configuration() -> TrackConfiguration {
        let maximum_record_body = vivid_protocol::media::video_body_len(16).unwrap();
        TrackConfiguration {
            direction: Default::default(),
            context_id: 1,
            surface_id: 1,
            track_id: 1,
            slot: SLOT_PRIMARY_VIDEO,
            mode: TrackMode::Timed,
            lane: LaneClass::Bulk,
            maximum_record_body,
            maximum_rate_millihertz: 30_000,
            maximum_encoded_bits_per_second: 1_000_000,
            maximum_records_per_second: 30,
            maximum_inflight_body_bytes: u64::from(maximum_record_body) * 2,
            kind: KindConfiguration::Video(VideoConfiguration {
                codec: "av1".into(),
                packetization: "av1-low-overhead-tu-v1".into(),
                extradata: vec![],
                coded_width: 1,
                coded_height: 1,
                profile: 0,
                level: 0,
                maximum_reorder_depth: 1,
                color_primaries: 1,
                transfer: 1,
                matrix: 0,
                signal_range: 1,
                aspect_numerator: 1,
                aspect_denominator: 1,
                maximum_access_unit_bytes: 16,
                codec_string: None,
                decoder_configuration: None,
            }),
            target_latency_us: 0,
            maximum_latency_us: 1_000_000,
            retained_pixel_charge: 1,
        }
    }

    fn publish_picture(scene: &SharedScene, track: TrackIdentity, id: u64, pts_us: i64) {
        let generation = scene.track_status(track).unwrap().state.channel_generation;
        scene
            .publish_decoded_frame(
                track,
                generation,
                Frame {
                    frame_id: id,
                    pts_us,
                    width: 1,
                    height: 1,
                    sar_num: 1,
                    sar_den: 1,
                    alpha_mode: ALPHA_STRAIGHT,
                    rgba: Arc::new(RgbaBuffer::new(vec![0, 0, 0, 255])),
                    damage: None,
                },
            )
            .unwrap();
    }

    fn bind_picture(scene: &SharedScene, owner: SessionIdentity) -> TrackIdentity {
        let context = owner.context(1).unwrap();
        let surface = context.surface(1).unwrap();
        let track = surface.track(1).unwrap();
        scene.register_session(owner, TargetGeneration::ONE).unwrap();
        scene.create_surface(surface, definition(1, 1)).unwrap();
        scene.create_track(track, timed_video_configuration()).unwrap();
        scene.accept_channel(track, ChannelGeneration::ONE, 1_024, 8).unwrap();
        publish_picture(scene, track, 1, 0);
        scene
            .activate_tracks(
                surface,
                SurfaceRevision::ONE,
                &[(SLOT_PRIMARY_VIDEO, 1, ChannelGeneration::ONE, MILESTONE_OUTPUT_READY)],
            )
            .unwrap();
        scene.begin_transaction(context, 1).unwrap();
        scene
            .queue_node_create(
                context,
                1,
                SceneNode {
                    owning_context_id: 1,
                    node_id: 1,
                    surface_context_id: 1,
                    surface_id: 1,
                    geometry: vec![
                        (0, Value::Unsigned(1)),
                        (1, Value::Unsigned(0)),
                        (2, Value::Unsigned(0)),
                        (3, Value::Unsigned(1 << 32)),
                        (4, Value::Unsigned(1 << 32)),
                        (5, Value::Unsigned(1)),
                    ],
                    fit: Fit::Contain,
                    linear_sampling: true,
                    z_index: 0,
                    visible: true,
                    opacity: u16::MAX,
                    clip: None,
                },
            )
            .unwrap();
        scene
            .commit_transaction(context, 1, TargetGeneration::ONE, Some(SceneRevision::ZERO))
            .unwrap();
        track
    }

    fn selected_picture(scene: &SharedScene, track: TrackIdentity) -> RenderItem {
        scene.snapshot().items.iter().find(|item| item.track_key == track).unwrap().clone()
    }

    #[test]
    fn a_submitted_picture_survives_later_publication_on_its_binding() {
        let scene = SharedScene::for_test();
        let track = bind_picture(&scene, session(6, 1));
        let first = selected_picture(&scene, track);
        publish_picture(&scene, track, 2, 42_000);
        scene.mark_presented(&first).unwrap();
        let status = scene.track_status(track).unwrap();
        assert_eq!(status.last_presented_pts_us, Some(0));
        assert_eq!(status.last_decoded_pts_us, Some(42_000));
        assert_eq!(status.last_presentation_id, 1);

        let final_picture = selected_picture(&scene, track);
        scene.detach_channel(track, ChannelGeneration::ONE).unwrap();
        assert!(matches!(scene.mark_presented(&first), Err(PresentationRejection::Superseded(_))));
        scene.mark_presented(&final_picture).unwrap();
        let status = scene.track_status(track).unwrap();
        assert_eq!(status.last_presented_pts_us, Some(42_000));
        assert_eq!(status.last_presentation_id, 2);
    }

    #[test]
    fn receipt_invalidation_is_isolated_to_the_changed_binding() {
        for change in ["flush", "advance", "resize", "slot", "recreate", "suspend"] {
            let scene = SharedScene::for_test();
            let owner = session(6, 1);
            let track = bind_picture(&scene, owner);
            let peer = bind_picture(&scene, session(7, 1));
            let selected = selected_picture(&scene, track);
            let peer_selected = selected_picture(&scene, peer);
            publish_picture(&scene, peer, 2, 42_000);
            let surface = track.surface();
            let status = scene.surface_status(surface).unwrap();
            match change {
                "flush" => {
                    scene.flush_playback(track, 2).unwrap();
                    publish_picture(&scene, track, 1, 0);
                },
                "advance" => {
                    let next = scene.advance_channel(track).unwrap().state.channel_generation;
                    scene.accept_channel(track, next, 1_024, 8).unwrap();
                    publish_picture(&scene, track, 1, 0);
                },
                "resize" => {
                    let mut resized = definition(1, 1);
                    resized.logical_width = 20;
                    scene
                        .update_surface(surface, status.revision, status.generation, resized)
                        .unwrap();
                },
                "slot" => {
                    let cleared = scene
                        .activate_tracks(
                            surface,
                            status.revision,
                            &[(SLOT_PRIMARY_VIDEO, 0, ChannelGeneration::ZERO, 0)],
                        )
                        .unwrap();
                    scene
                        .activate_tracks(
                            surface,
                            cleared.revision,
                            &[(
                                SLOT_PRIMARY_VIDEO,
                                1,
                                ChannelGeneration::ONE,
                                MILESTONE_OUTPUT_READY,
                            )],
                        )
                        .unwrap();
                },
                "recreate" => {
                    scene.remove_session(owner);
                    assert_eq!(bind_picture(&scene, owner), track);
                },
                "suspend" => scene.suspend_session(owner),
                _ => unreachable!(),
            }
            assert!(
                matches!(
                    scene.mark_presented(&selected),
                    Err(PresentationRejection::Superseded(_))
                ),
                "{change}"
            );
            assert_eq!(scene.track_status(track).unwrap().last_presentation_id, 0, "{change}");
            scene.mark_presented(&peer_selected).unwrap();
            let peer_status = scene.track_status(peer).unwrap();
            assert_eq!(peer_status.last_presented_pts_us, Some(0), "{change}");
            assert_eq!(peer_status.last_decoded_pts_us, Some(42_000), "{change}");
            assert_eq!(peer_status.last_presentation_id, 1, "{change}");
        }
    }

    #[test]
    fn authenticated_anchor_positions_and_retains_a_clean_goodbye_poster() {
        let scene = SharedScene::for_test();
        let session = session(2, 1);
        let context = session.context(1).unwrap();
        let surface_identity = context.surface(1).unwrap();
        let track_identity = surface_identity.track(1).unwrap();
        let anchor_identity = context.anchor(9).unwrap();
        scene.register_session(session, TargetGeneration::ONE).unwrap();
        scene.create_surface(surface_identity, definition(1, 1)).unwrap();
        scene
            .create_track(
                track_identity,
                TrackConfiguration {
                    direction: Default::default(),
                    context_id: 1,
                    surface_id: 1,
                    track_id: 1,
                    slot: SLOT_RASTER,
                    mode: TrackMode::Live,
                    lane: LaneClass::Bulk,
                    maximum_record_body: 128,
                    maximum_rate_millihertz: 1_000,
                    maximum_encoded_bits_per_second: 8_192,
                    maximum_records_per_second: 1,
                    maximum_inflight_body_bytes: 1_024,
                    kind: KindConfiguration::Raster(RasterConfiguration {
                        width: 1,
                        height: 1,
                        alpha_mode: ALPHA_STRAIGHT,
                        delta_enabled: false,
                        maximum_delta_operations: 1,
                        zstd_enabled: false,
                    }),
                    target_latency_us: 0,
                    maximum_latency_us: 1_000_000,
                    retained_pixel_charge: 1,
                },
            )
            .unwrap();
        scene.accept_channel(track_identity, ChannelGeneration::ONE, 1_024, 8).unwrap();
        scene
            .publish_frame(
                track_identity,
                ChannelGeneration::ONE,
                80,
                1,
                1,
                true,
                2,
                Frame {
                    frame_id: 1,
                    pts_us: 0,
                    width: 1,
                    height: 1,
                    sar_num: 1,
                    sar_den: 1,
                    alpha_mode: ALPHA_STRAIGHT,
                    rgba: Arc::new(RgbaBuffer::new(vec![255, 0, 0, 255])),
                    damage: None,
                },
            )
            .unwrap();
        assert_eq!(scene.track_status(track_identity).unwrap().last_media_record_sequence, 2);
        assert!(scene.mark_eos(track_identity, ChannelGeneration::ONE, 1, 1).is_err());
        scene.mark_eos(track_identity, ChannelGeneration::ONE, 1, 2).unwrap();
        scene
            .activate_tracks(
                surface_identity,
                SurfaceRevision::ONE,
                &[(SLOT_RASTER, 1, ChannelGeneration::ONE, MILESTONE_OUTPUT_READY)],
            )
            .unwrap();
        scene.add_anchor(anchor_identity, 3, 5, false).unwrap();
        scene.begin_transaction(context, 1).unwrap();
        scene
            .queue_node_create(
                context,
                1,
                SceneNode {
                    owning_context_id: 1,
                    node_id: 1,
                    surface_context_id: 1,
                    surface_id: 1,
                    geometry: vec![
                        (0, Value::Unsigned(2)),
                        (1, Value::Unsigned(0)),
                        (2, Value::Unsigned(0)),
                        (3, Value::Unsigned(2_u64 << 32)),
                        (4, Value::Unsigned(1_u64 << 32)),
                        (5, Value::Unsigned(1)),
                        (6, Value::Unsigned(1)),
                        (7, Value::Unsigned(9)),
                    ],
                    fit: vivid_protocol::scene::Fit::Contain,
                    linear_sampling: true,
                    z_index: 0,
                    visible: true,
                    opacity: u16::MAX,
                    clip: None,
                },
            )
            .unwrap();
        scene
            .commit_transaction(context, 1, TargetGeneration::ONE, Some(SceneRevision::ZERO))
            .unwrap();
        let item = scene.snapshot().items[0].clone();
        assert_eq!((item.x, item.y), (3_i64 << 32, 5_i64 << 32));

        scene.detach_session(session);
        assert_eq!(scene.snapshot().items.len(), 1);
        assert!(scene.scroll_anchors(0, 24, 2, 0).is_empty());
        assert_eq!(scene.snapshot().items[0].y, 3_i64 << 32);

        assert!(scene.set_alternate_screen(true).is_empty());
        assert!(scene.snapshot().items.is_empty());
        assert!(
            scene.clear_terminal().is_empty(),
            "clearing the alternate screen must preserve a primary-screen anchor"
        );
        assert!(scene.set_alternate_screen(false).is_empty());
        assert_eq!(scene.snapshot().items.len(), 1);

        assert_eq!(scene.clear_terminal(), vec![anchor_identity]);
        assert!(scene.snapshot().items.is_empty());
    }

    #[test]
    fn synchronized_start_waits_for_target_picture_and_audio_without_a_deadline() {
        let scene = SharedScene::for_test();
        let owner = session(3, 1);
        let context = owner.context(1).unwrap();
        let surface_identity = context.surface(1).unwrap();
        let track_identity = surface_identity.track(1).unwrap();
        scene.register_session(owner, TargetGeneration::ONE).unwrap();
        scene.create_surface(surface_identity, definition(1, 1)).unwrap();
        scene.create_track(track_identity, timed_video_configuration()).unwrap();
        scene.accept_channel(track_identity, ChannelGeneration::ONE, 1_024, 8).unwrap();
        scene
            .publish_decoded_frame(
                track_identity,
                ChannelGeneration::ONE,
                Frame {
                    frame_id: 1,
                    pts_us: 0,
                    width: 1,
                    height: 1,
                    sar_num: 1,
                    sar_den: 1,
                    alpha_mode: ALPHA_STRAIGHT,
                    rgba: Arc::new(RgbaBuffer::new(vec![0, 0, 0, 255])),
                    damage: None,
                },
            )
            .unwrap();
        scene
            .activate_tracks(
                surface_identity,
                SurfaceRevision::ONE,
                &[(SLOT_PRIMARY_VIDEO, 1, ChannelGeneration::ONE, MILESTONE_OUTPUT_READY)],
            )
            .unwrap();

        let other_session = session(3, 2);
        scene.register_session(other_session, TargetGeneration::ONE).unwrap();
        let other_surface = other_session.context(1).unwrap().surface(1).unwrap();
        let other_track = other_surface.track(1).unwrap();
        scene.create_surface(other_surface, definition(1, 1)).unwrap();
        let config = scene.lock().tracks[&track_identity].configuration.clone();
        scene.create_track(other_track, config).unwrap();
        let other_revision = scene.track_status(other_track).unwrap().state.revision;
        scene
            .configure_playback(track_identity, 1_000_001, vivid_sdk::StartPolicy::Synchronized)
            .unwrap();
        assert_eq!(scene.playback_state(track_identity, None), Some((1, 1_000_001)));
        assert!(!scene.try_start_synchronized(track_identity, true));
        let mut frame = (*scene.latest_frame(track_identity).unwrap()).clone();
        frame.pts_us = 1_040_000;
        scene.publish_decoded_frame(track_identity, ChannelGeneration::ONE, frame).unwrap();
        assert!(!scene.try_start_synchronized(track_identity, false));
        assert_eq!(scene.playback_state(track_identity, None), Some((1, 1_000_001)));
        assert!(scene.try_start_synchronized(track_identity, true));
        assert_eq!(scene.playback_state(track_identity, None).unwrap().0, 2);
        assert!(!scene.try_start_synchronized(track_identity, true));
        assert_eq!(scene.track_status(other_track).unwrap().state.revision, other_revision);
        assert!(scene.playback_state(other_track, None).is_none());
        scene
            .configure_playback(track_identity, 2_000_000, vivid_sdk::StartPolicy::Synchronized)
            .unwrap();
        scene.pause_playback(track_identity).unwrap();
        assert!(!scene.try_start_synchronized(track_identity, true));
        assert_eq!(scene.playback_state(track_identity, None), Some((3, 2_000_000)));
    }
    #[test]
    fn a_complete_priming_record_precedes_playback_clock_pacing() {
        let scene = SharedScene::for_test();
        let session = session(3, 1);
        let context = session.context(1).unwrap();
        let surface_identity = context.surface(1).unwrap();
        let track_identity = surface_identity.track(1).unwrap();
        let maximum_record_body = vivid_protocol::media::video_body_len(16).unwrap();
        scene.register_session(session, TargetGeneration::ONE).unwrap();
        scene.create_surface(surface_identity, definition(1, 1)).unwrap();
        scene
            .create_track(
                track_identity,
                TrackConfiguration {
                    direction: Default::default(),
                    context_id: 1,
                    surface_id: 1,
                    track_id: 1,
                    slot: SLOT_PRIMARY_VIDEO,
                    mode: TrackMode::Timed,
                    lane: LaneClass::Bulk,
                    maximum_record_body,
                    maximum_rate_millihertz: 30_000,
                    maximum_encoded_bits_per_second: 1_000_000,
                    maximum_records_per_second: 30,
                    maximum_inflight_body_bytes: u64::from(maximum_record_body) * 2,
                    kind: KindConfiguration::Video(VideoConfiguration {
                        codec: "av1".into(),
                        packetization: "av1-low-overhead-tu-v1".into(),
                        extradata: vec![],
                        coded_width: 1,
                        coded_height: 1,
                        profile: 0,
                        level: 0,
                        maximum_reorder_depth: 1,
                        color_primaries: 1,
                        transfer: 1,
                        matrix: 0,
                        signal_range: 1,
                        aspect_numerator: 1,
                        aspect_denominator: 1,
                        maximum_access_unit_bytes: 16,
                        codec_string: None,
                        decoder_configuration: None,
                    }),
                    target_latency_us: 0,
                    maximum_latency_us: 1_000_000,
                    retained_pixel_charge: 1,
                },
            )
            .unwrap();
        scene.accept_channel(track_identity, ChannelGeneration::ONE, 1_024, 8).unwrap();
        scene
            .publish_decoded_frame(
                track_identity,
                ChannelGeneration::ONE,
                Frame {
                    frame_id: 1,
                    pts_us: 0,
                    width: 1,
                    height: 1,
                    sar_num: 1,
                    sar_den: 1,
                    alpha_mode: ALPHA_STRAIGHT,
                    rgba: Arc::new(RgbaBuffer::new(vec![0, 0, 0, 255])),
                    damage: None,
                },
            )
            .unwrap();
        scene
            .activate_tracks(
                surface_identity,
                SurfaceRevision::ONE,
                &[(SLOT_PRIMARY_VIDEO, 1, ChannelGeneration::ONE, MILESTONE_OUTPUT_READY)],
            )
            .unwrap();

        let priming_scene = scene.clone();
        let (priming_done_tx, priming_done_rx) = std::sync::mpsc::channel();
        let priming = std::thread::spawn(move || {
            let result =
                priming_scene.wait_until_due(track_identity, ChannelGeneration::ONE, 20_000, true);
            priming_done_tx.send(()).unwrap();
            result
        });
        if priming_done_rx.recv_timeout(Duration::from_millis(250)).is_err() {
            scene.start_playback(track_identity, 0).unwrap();
            let _ = priming.join();
            panic!("all decoder outputs from the priming record must finish before PLAY");
        }
        priming.join().unwrap().unwrap();

        let waiting_scene = scene.clone();
        let waiting = std::thread::spawn(move || {
            waiting_scene.wait_until_due(track_identity, ChannelGeneration::ONE, 40_000, false)
        });
        std::thread::sleep(Duration::from_millis(10));
        assert!(
            !waiting.is_finished(),
            "a second decoded frame must not replace the priming frame before PLAY"
        );

        let playback_started = Instant::now();
        scene.start_playback(track_identity, 0).unwrap();
        waiting.join().unwrap().unwrap();
        assert!(playback_started.elapsed() >= Duration::from_millis(25));
        assert!(matches!(
            scene.evaluate_track_wait(track_identity, ChannelGeneration::ONE, 5, None),
            TrackWaitEvaluation::Satisfied(_)
        ));

        // A seek installs its exact target as a frozen clock: PLAY says where the replacement
        // timeline starts so pre-roll pictures before it can be discarded, and PAUSE keeps that
        // clock from running while linked audio is still being restarted. The first frame at the
        // target primes immediately; everything after it waits for the authoritative PLAY that
        // starts picture and sound together.
        scene.flush_playback(track_identity, 1).unwrap();
        scene.start_playback(track_identity, 1_000_000).unwrap();
        scene.pause_playback(track_identity).unwrap();
        assert_eq!(scene.playback_start_pts_us(track_identity), Some(1_000_000));
        scene.wait_until_due(track_identity, ChannelGeneration::ONE, 1_000_000, true).unwrap();
        scene
            .publish_decoded_frame(
                track_identity,
                ChannelGeneration::ONE,
                Frame {
                    frame_id: 2,
                    pts_us: 1_000_000,
                    width: 1,
                    height: 1,
                    sar_num: 1,
                    sar_den: 1,
                    alpha_mode: ALPHA_STRAIGHT,
                    rgba: Arc::new(RgbaBuffer::new(vec![0, 0, 0, 255])),
                    damage: None,
                },
            )
            .unwrap();
        // The exact start belongs to the epoch it was published for. A relay forwards PLAY without
        // the FLUSH that preceded it, so a start naming a timeline this track already left must
        // not discard the new epoch's output wholesale.
        scene.flush_playback(track_identity, 2).unwrap();
        assert_eq!(scene.playback_start_pts_us(track_identity), None);
        scene.start_playback(track_identity, 1_000_000).unwrap();
        assert_eq!(scene.playback_start_pts_us(track_identity), Some(1_000_000));
        scene.flush_playback(track_identity, 3).unwrap();
        scene.start_playback(track_identity, 1_000_000).unwrap();
        scene.pause_playback(track_identity).unwrap();
        scene.wait_until_due(track_identity, ChannelGeneration::ONE, 1_000_000, true).unwrap();
        scene
            .publish_decoded_frame(
                track_identity,
                ChannelGeneration::ONE,
                Frame {
                    frame_id: 3,
                    pts_us: 1_000_000,
                    width: 1,
                    height: 1,
                    sar_num: 1,
                    sar_den: 1,
                    alpha_mode: ALPHA_STRAIGHT,
                    rgba: Arc::new(RgbaBuffer::new(vec![0, 0, 0, 255])),
                    damage: None,
                },
            )
            .unwrap();

        let held_scene = scene.clone();
        let held = std::thread::spawn(move || {
            held_scene.wait_until_due(track_identity, ChannelGeneration::ONE, 1_040_000, true)
        });
        std::thread::sleep(Duration::from_millis(20));
        assert!(
            !held.is_finished(),
            "a frozen seek clock must hold every output past its exact target"
        );
        let seek_clock = Instant::now();
        scene.start_playback(track_identity, 1_000_000).unwrap();
        held.join().unwrap().unwrap();
        assert!(seek_clock.elapsed() >= Duration::from_millis(25));
        scene.pause_playback_at(track_identity, Some(1_005_000)).unwrap();
        assert_eq!(scene.playback_start_pts_us(track_identity), Some(1_000_000));
        assert_eq!(scene.playback_position_pts_us(track_identity), Some(1_005_000));
        assert!(
            !scene.paused_frame_due(track_identity, ChannelGeneration::ONE, 1_040_000).unwrap(),
            "the physical pause observation must not become a new seek target"
        );

        // A gateway replacement can prime an earlier picture before receiving PLAY(target).
        // A target between pictures must release exactly the first following picture, without
        // waiting for resume or changing the frozen position.
        scene.start_playback(track_identity, 1_015_000).unwrap();
        scene.pause_playback_at(track_identity, Some(1_015_000)).unwrap();
        let target_scene = scene.clone();
        let (done, received) = std::sync::mpsc::channel();
        let target = std::thread::spawn(move || {
            let result = target_scene.wait_until_due(
                track_identity,
                ChannelGeneration::ONE,
                1_040_000,
                false,
            );
            let _ = done.send(result);
        });
        if received.recv_timeout(Duration::from_millis(250)).is_err() {
            scene.start_playback(track_identity, 1_040_000).unwrap();
            target.join().unwrap();
            panic!("paused seek failed to release the first picture after its target");
        }
        target.join().unwrap();
        assert_eq!(scene.playback_position_pts_us(track_identity), Some(1_015_000));
        let mut frame = (*scene.latest_frame(track_identity).unwrap()).clone();
        frame.frame_id = 4;
        frame.pts_us = 1_040_000;
        scene.publish_decoded_frame(track_identity, ChannelGeneration::ONE, frame).unwrap();
        let next_scene = scene.clone();
        let next = std::thread::spawn(move || {
            next_scene.wait_until_due(track_identity, ChannelGeneration::ONE, 1_080_000, false)
        });
        std::thread::sleep(Duration::from_millis(20));
        assert!(!next.is_finished(), "paused seek released more than one target picture");
        scene.start_playback(track_identity, 1_080_000).unwrap();
        next.join().unwrap().unwrap();

        scene.mark_eos(track_identity, ChannelGeneration::ONE, 3, 0).unwrap();
        scene.mark_buffered_ended(track_identity, ChannelGeneration::ONE).unwrap();
        assert!(matches!(
            scene.evaluate_track_wait(track_identity, ChannelGeneration::ONE, 6, None),
            TrackWaitEvaluation::Satisfied(_)
        ));
        assert!(scene.lose_track(track_identity, ChannelGeneration::ONE).unwrap().is_some());
        assert!(matches!(
            scene.evaluate_track_wait(
                track_identity,
                ChannelGeneration::ONE,
                2,
                Some(MILESTONE_OUTPUT_READY)
            ),
            TrackWaitEvaluation::Lost
        ));
        assert!(matches!(
            scene.evaluate_track_wait(track_identity, ChannelGeneration::ONE, 9, None),
            TrackWaitEvaluation::Satisfied(_)
        ));
    }
}
