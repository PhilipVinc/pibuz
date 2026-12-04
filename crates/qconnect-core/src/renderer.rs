use serde::{Deserialize, Serialize};

use crate::QueueItem;

/// The wire's `playing_state` for "I do not know". The other states are the
/// app layer's business; this one the reducer must recognise to not cache it.
const PLAYING_STATE_UNKNOWN: i32 = 0;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct QConnectRendererState {
    pub active: Option<bool>,
    pub playing_state: Option<i32>,
    pub current_position_ms: Option<u64>,
    /// Duration of the track this renderer is on. NOT part of the cloud's
    /// renderer view — no session or command payload carries it — but the
    /// renderer itself knows, and the SetState echo has to be able to state a
    /// duration instead of reporting null and blanking the controller display.
    /// Written only by the renderer (`update_renderer_duration`); the reducer
    /// never touches it.
    #[serde(default)]
    pub current_duration_ms: Option<u64>,
    pub current_track: Option<QueueItem>,
    pub next_track: Option<QueueItem>,
    pub volume: Option<i32>,
    pub volume_delta: Option<i32>,
    pub muted: Option<bool>,
    pub max_audio_quality: Option<i32>,
    pub loop_mode: Option<i32>,
    pub shuffle_mode: Option<bool>,
    pub updated_at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RendererCommand {
    SetState {
        playing_state: Option<i32>,
        current_position_ms: Option<u64>,
        current_track: Option<QueueItem>,
        next_track: Option<QueueItem>,
    },
    SetVolume {
        volume: Option<i32>,
        volume_delta: Option<i32>,
    },
    SetActive {
        active: bool,
    },
    SetMaxAudioQuality {
        max_audio_quality: i32,
    },
    SetLoopMode {
        loop_mode: i32,
    },
    SetShuffleMode {
        shuffle_mode: bool,
    },
    MuteVolume {
        value: bool,
    },
}

pub fn apply_renderer_command(
    state: &mut QConnectRendererState,
    command: &RendererCommand,
    now_ms: u64,
) {
    match command {
        RendererCommand::SetState {
            playing_state,
            current_position_ms,
            current_track,
            next_track,
        } => {
            // Only overwrite fields when the server provides a value.
            // Server pause/resume commands send None for position and tracks,
            // but the renderer should retain the last known values so that
            // subsequent renderer reports include them correctly.
            //
            // UNKNOWN is not a value either. It is what a controller that has
            // just joined says before it has seen a state (issue #27), and it
            // instructs nothing. Cached, it outlived its frame: a skip that
            // states no playing state resolved to it and loaded nothing, and
            // the answer to the join told the cloud UNKNOWN while we played.
            if playing_state.is_some_and(|state| state != PLAYING_STATE_UNKNOWN) {
                state.playing_state = *playing_state;
            }
            if current_position_ms.is_some() {
                state.current_position_ms = *current_position_ms;
            } else if let Some(track) = current_track {
                // A different track named without a position starts from the
                // top. Keeping the cached position would leave the OUTGOING
                // track's time on the new one: the answer to the skip showed
                // it on the controller, and the state-only play the cloud
                // sends behind the skip read it back as a seek (issue #27).
                // The same track re-named — a queue item id refresh — keeps
                // its place.
                let same_track = state
                    .current_track
                    .as_ref()
                    .is_some_and(|cached| cached.track_id == track.track_id);
                if !same_track {
                    state.current_position_ms = Some(0);
                }
            }
            if current_track.is_some() {
                state.current_track = current_track.clone();
            }
            if next_track.is_some() {
                state.next_track = next_track.clone();
            }
        }
        RendererCommand::SetVolume {
            volume,
            volume_delta,
        } => {
            if let Some(volume) = volume {
                state.volume = Some(*volume);
            }
            if let Some(volume_delta) = volume_delta {
                state.volume_delta = Some(*volume_delta);
                if let Some(current) = state.volume {
                    let next = current.saturating_add(*volume_delta).clamp(0, 100);
                    state.volume = Some(next);
                }
            }
        }
        RendererCommand::SetActive { active } => {
            state.active = Some(*active);
        }
        RendererCommand::SetMaxAudioQuality { max_audio_quality } => {
            state.max_audio_quality = Some(*max_audio_quality);
        }
        RendererCommand::SetLoopMode { loop_mode } => {
            state.loop_mode = Some(*loop_mode);
        }
        RendererCommand::SetShuffleMode { shuffle_mode } => {
            state.shuffle_mode = Some(*shuffle_mode);
        }
        RendererCommand::MuteVolume { value } => {
            state.muted = Some(*value);
        }
    }

    state.updated_at_ms = now_ms;
}

#[cfg(test)]
mod tests {
    use crate::{apply_renderer_command, QConnectRendererState, QueueItem, RendererCommand};

    #[test]
    fn set_state_replaces_renderer_cursor() {
        let mut state = QConnectRendererState::default();
        let current_track = QueueItem {
            track_context_uuid: "ctx-a".to_string(),
            track_id: 11,
            queue_item_id: 101,
        };
        let next_track = QueueItem {
            track_context_uuid: "ctx-a".to_string(),
            track_id: 12,
            queue_item_id: 102,
        };

        apply_renderer_command(
            &mut state,
            &RendererCommand::SetState {
                playing_state: Some(2),
                current_position_ms: Some(42_123),
                current_track: Some(current_track.clone()),
                next_track: Some(next_track.clone()),
            },
            900,
        );

        assert_eq!(state.playing_state, Some(2));
        assert_eq!(state.current_position_ms, Some(42_123));
        assert_eq!(state.current_track, Some(current_track));
        assert_eq!(state.next_track, Some(next_track));
        assert_eq!(state.updated_at_ms, 900);
    }

    #[test]
    fn volume_delta_updates_current_volume_when_known() {
        let mut state = QConnectRendererState {
            volume: Some(45),
            ..Default::default()
        };

        apply_renderer_command(
            &mut state,
            &RendererCommand::SetVolume {
                volume: None,
                volume_delta: Some(8),
            },
            1000,
        );
        assert_eq!(state.volume, Some(53));
        assert_eq!(state.volume_delta, Some(8));
        assert_eq!(state.updated_at_ms, 1000);
    }

    #[test]
    fn set_state_none_does_not_overwrite_existing_values() {
        let current_track = QueueItem {
            track_context_uuid: "ctx-a".to_string(),
            track_id: 11,
            queue_item_id: 101,
        };
        let mut state = QConnectRendererState {
            playing_state: Some(2),
            current_position_ms: Some(30_000),
            current_track: Some(current_track.clone()),
            ..Default::default()
        };

        // Simulate a server pause command that sends None for position/tracks
        apply_renderer_command(
            &mut state,
            &RendererCommand::SetState {
                playing_state: Some(3),
                current_position_ms: None,
                current_track: None,
                next_track: None,
            },
            1500,
        );

        assert_eq!(state.playing_state, Some(3)); // updated
        assert_eq!(state.current_position_ms, Some(30_000)); // retained
        assert_eq!(state.current_track, Some(current_track)); // retained
    }

    fn item(track_id: u64, queue_item_id: u64) -> QueueItem {
        QueueItem {
            track_context_uuid: "ctx-a".to_string(),
            track_id,
            queue_item_id,
        }
    }

    fn set_state(
        playing_state: Option<i32>,
        current_position_ms: Option<u64>,
        current_track: Option<QueueItem>,
    ) -> RendererCommand {
        RendererCommand::SetState {
            playing_state,
            current_position_ms,
            current_track,
            next_track: None,
        }
    }

    /// A joining controller's UNKNOWN keeps the state it last knew (issue #27).
    #[test]
    fn an_unknown_playing_state_does_not_overwrite_a_known_one() {
        let mut state = QConnectRendererState {
            playing_state: Some(2),
            ..Default::default()
        };
        apply_renderer_command(
            &mut state,
            &set_state(Some(0), Some(0), Some(item(11, 0))),
            1,
        );
        assert_eq!(state.playing_state, Some(2));
        assert_eq!(
            state.current_track,
            Some(item(11, 0)),
            "the rest still lands"
        );
    }

    /// A skip that states no position starts the new track at 0; a re-named
    /// track keeps its place (issue #27).
    #[test]
    fn a_new_track_without_a_position_resets_the_position() {
        let mut state = QConnectRendererState {
            current_position_ms: Some(16_000),
            current_track: Some(item(11, 1)),
            ..Default::default()
        };
        apply_renderer_command(&mut state, &set_state(None, None, Some(item(11, 4))), 1);
        assert_eq!(
            state.current_position_ms,
            Some(16_000),
            "same track, new item id"
        );

        apply_renderer_command(&mut state, &set_state(None, None, Some(item(12, 2))), 2);
        assert_eq!(state.current_position_ms, Some(0));
        assert_eq!(state.current_track, Some(item(12, 2)));
    }
}
