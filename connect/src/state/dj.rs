//! Spotify's DJ plays ordered sets, and Spotify marks where each one starts:
//! a new `segment` whose first track carries a `jump` line. Changing sets
//! jumps to that track, not to the next one.

use super::{ConnectState, context::ContextType, provider::IsProvider};
use crate::{core::Error, playback::player::DjSet};

/// What the DJ's context metadata names its session by.
const LEXICON_CONTEXT_URL: &str = "lexicon_context_url";
const LEXICON_SESSION_PREFIX: &str = "hm://lexicon-session-provider/";

impl ConnectState {
    /// Whether the active context is a DJ session.
    pub fn is_dj(&self) -> bool {
        let player = self.player();
        player.context_metadata.contains_key(LEXICON_CONTEXT_URL)
            || player.context_url.starts_with(LEXICON_SESSION_PREFIX)
    }

    /// Where the next set starts, when it is ready and a jump is allowed:
    /// only in order and without repeat, as Spotify's clients allow it.
    pub fn next_dj_set(&self) -> Option<DjSet> {
        let options = &self.player().options;
        if !self.is_dj()
            || options.shuffling_context
            || options.repeating_context
            || options.repeating_track
        {
            return None;
        }
        let current_segment = self.player().track.metadata.get("segment");
        let mut consumed = Vec::new();
        for track in &self.player().next_tracks {
            if track.is_queue() || track.is_unavailable() || !track.is_context() {
                continue;
            }
            consumed.push(track.uri.clone());
            let new_segment = track
                .metadata
                .get("segment")
                .is_some_and(|segment| Some(segment) != current_segment);
            let introduced = track
                .metadata
                .get("narration.jump.ssml")
                .is_some_and(|script| !script.trim().is_empty());
            if new_segment && introduced && !track.uid.is_empty() {
                return Some(DjSet {
                    uri: track.uri.clone(),
                    uid: track.uid.clone(),
                    consumed,
                });
            }
        }
        None
    }

    /// Makes the next set's first track current, keeping the manual queue and
    /// dropping only the rest of this set. Refuses a uid that is no longer the
    /// next set's, so a late click can't land on a set that moved on.
    pub fn jump_to_dj_set(&mut self, expected_uid: &str) -> Result<(), Error> {
        let next = self
            .next_dj_set()
            .filter(|next| next.uid == expected_uid)
            .ok_or_else(|| {
                Error::failed_precondition("the DJ's next set changed or isn't ready")
            })?;
        let context = self.get_context(ContextType::Default)?;
        let index = Self::find_index_in_context(context, |track| track.uid == next.uid)?;
        self.set_active_context(ContextType::Default);
        self.set_current_track(index)?;
        self.reset_playback_to_position(Some(index))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        core::{Session, SessionConfig},
        protocol::{
            context::Context, context_page::ContextPage, context_track::ContextTrack,
            player::ProvidedTrack,
        },
        state::ConnectConfig,
    };
    use std::collections::HashMap;

    fn track(uid: &str, segment: &str, jump: bool) -> ContextTrack {
        let mut metadata = HashMap::from([("segment".into(), segment.into())]);
        if jump {
            metadata.insert(
                "narration.jump.ssml".into(),
                "<speak>Switching it up</speak>".into(),
            );
        }
        ContextTrack {
            uri: Some("spotify:track:0000000000000000000001".into()),
            uid: Some(uid.into()),
            metadata,
            ..Default::default()
        }
    }

    fn dj_context() -> Context {
        Context {
            uri: Some("spotify:playlist:37i9dQZF1EYkqdzj48dyYq".into()),
            metadata: HashMap::from([(
                LEXICON_CONTEXT_URL.into(),
                "hm://lexicon-session-provider/context-resolve/v2/session".into(),
            )]),
            pages: vec![ContextPage {
                tracks: vec![
                    track("a", "one", false),
                    track("b", "one", false),
                    track("c", "two", true),
                    track("d", "two", false),
                ],
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    fn playing(context: Context) -> ConnectState {
        let session = Session::new(SessionConfig::default(), None);
        let mut state = ConnectState::new(ConnectConfig::default(), &session);
        state.update_context(context, ContextType::Default).unwrap();
        state.set_active_context(ContextType::Default);
        state.set_current_track(0).unwrap();
        state.reset_playback_to_position(Some(0)).unwrap();
        state
    }

    #[tokio::test]
    async fn the_jump_is_occurrence_aware_and_keeps_the_manual_queue() {
        let mut state = playing(dj_context());
        state.add_to_queue(
            ProvidedTrack {
                uri: "spotify:track:0000000000000000000002".into(),
                ..Default::default()
            },
            true,
        );
        let next = state.next_dj_set().unwrap();
        assert_eq!(next.uid, "c", "the same track, but the new set's row");
        assert_eq!(next.consumed.len(), 2, "b and c, not the queued track");

        assert!(state.jump_to_dj_set("stale").is_err());
        assert_eq!(state.player().track.uid, "a");

        state.jump_to_dj_set("c").unwrap();
        assert_eq!(state.player().track.uid, "c");
        assert!(state.player().next_tracks[0].is_queue());
        assert_eq!(state.player().next_tracks[1].uid, "d");
        assert!(state.next_dj_set().is_none(), "no set after the last");
    }

    #[tokio::test]
    async fn repeat_and_shuffle_hold_the_jump_back() {
        let mut state = playing(dj_context());
        state.set_repeat_context(true);
        assert!(state.next_dj_set().is_none());
        state.set_repeat_context(false);
        state.set_repeat_track(true);
        assert!(state.next_dj_set().is_none());
        state.set_repeat_track(false);
        assert!(state.next_dj_set().is_some());
    }

    #[tokio::test]
    async fn the_dj_plays_in_order() {
        let mut state = playing(dj_context());
        state.handle_shuffle(true).unwrap();
        assert!(!state.shuffling_context());
        assert_eq!(state.player().track.uid, "a");
        assert_eq!(state.next_dj_set().unwrap().uid, "c");
    }

    #[tokio::test]
    async fn an_ordinary_playlist_is_not_the_dj() {
        let mut context = dj_context();
        context.metadata.clear();
        let mut state = playing(context);
        assert!(!state.is_dj());
        assert!(state.next_dj_set().is_none());
        state.handle_shuffle(true).unwrap();
        assert!(state.shuffling_context(), "other contexts still shuffle");
    }
}
