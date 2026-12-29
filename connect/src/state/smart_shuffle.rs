//! Spotify's Smart Shuffle plays a playlist through a lens that mixes Spotify's
//! recommendations in. Clients switch it with a player mode, and each
//! recommendation names its own provider.

use super::{
    ConnectState, StateError, context::ContextType, metadata::Metadata, provider::IsProvider,
};
use crate::core::Error;
use rand::{SeedableRng, rngs::SmallRng, seq::SliceRandom};
use std::collections::HashMap;

const MODE: &str = "context_enhancement";
const MODE_ON: &str = "RECOMMENDATION";

const LENS: &str = "?spotify-apply-lenses=enhance";
/// Where a track belongs in Spotify's own mixed order, as `d(27.0)`.
const DISTRIBUTION: &str = "shuffle.distribution";
const ENHANCED_CONTEXT: &str = "enhanced_context";

const PLAYLIST_PREFIX: &str = "spotify:playlist:";
/// The lens reads playlists alone. This one stands for the Liked Songs of
/// whoever asks for it.
const LIKED_SONGS_PLAYLIST: &str = "spotify:playlist:37i9dQZF1F5p3rmiWPIYgZ";

/// The playlist Smart Shuffle reads for a context, for those it works on.
pub fn enhanced_playlist(context_uri: &str) -> Option<&str> {
    let liked_songs = context_uri == "spotify:collection:tracks"
        || (context_uri.starts_with("spotify:user:") && context_uri.ends_with(":collection"));
    if liked_songs {
        Some(LIKED_SONGS_PLAYLIST)
    } else {
        context_uri
            .starts_with(PLAYLIST_PREFIX)
            .then_some(context_uri)
    }
}

pub fn through_lens(uri: &str) -> String {
    format!("{uri}{LENS}")
}

pub fn names_lens(url: &str) -> bool {
    url.ends_with(LENS)
}

/// What a set of player modes says about Smart Shuffle, if anything.
pub fn mode(modes: &HashMap<String, String>) -> Option<bool> {
    modes.get(MODE).map(|mode| mode == MODE_ON)
}

fn distribution(track: &impl Metadata) -> Option<f64> {
    track
        .get(DISTRIBUTION)?
        .strip_prefix("d(")?
        .strip_suffix(')')?
        .parse()
        .ok()
}

impl ConnectState {
    pub fn smart_shuffle(&self) -> bool {
        mode(&self.player().options.modes).unwrap_or_default()
    }

    pub fn set_smart_shuffle(&mut self, on: bool) {
        self.add_options_if_empty();
        if let Some(options) = self.player_mut().options.as_mut() {
            if on {
                options.modes.insert(MODE.into(), MODE_ON.into());
            } else {
                options.modes.remove(MODE);
            }
        }
    }

    /// Whether the loaded context has recommendations mixed in.
    pub fn is_enhanced(&self) -> bool {
        self.get_context(ContextType::Default)
            .is_ok_and(|ctx| ctx.enhanced)
    }

    /// Where the playlist's own track `index` is in the loaded context, which
    /// recommendations may have shifted.
    pub fn own_track_position(&self, index: usize) -> usize {
        self.get_context(ContextType::Default)
            .ok()
            .filter(|ctx| ctx.enhanced)
            .and_then(|ctx| {
                ctx.tracks
                    .iter()
                    .enumerate()
                    .filter(|(_, track)| !track.is_enhanced())
                    .nth(index)
            })
            .map_or(index, |(position, _)| position)
    }

    /// Shuffles the playlist's own tracks and the recommendations each among
    /// themselves, keeping Spotify's spacing between the two.
    pub(super) fn shuffle_enhanced(&mut self, seed: u64, initial_track: &str) {
        let Ok(ctx) = self.get_context_mut(ContextType::Default) else {
            return;
        };

        let mut spacing: Vec<_> = ctx
            .tracks
            .iter()
            .map(|track| {
                let slot = distribution(track).unwrap_or(f64::MAX);
                (slot, track.is_enhanced())
            })
            .collect();
        spacing.sort_by(|a, b| a.0.total_cmp(&b.0));

        let (mut picks, mut own): (Vec<_>, Vec<_>) = std::mem::take(&mut *ctx.tracks)
            .into_iter()
            .partition(IsProvider::is_enhanced);
        let mut rng = SmallRng::seed_from_u64(seed);
        picks.shuffle(&mut rng);
        own.shuffle(&mut rng);

        let mut first = None;
        for tracks in [&mut own, &mut picks] {
            if first.is_none() {
                first = tracks
                    .iter()
                    .position(|track| track.uri == initial_track)
                    .map(|position| tracks.remove(position));
            }
        }
        if let Some(first) = &first {
            let taken = spacing
                .iter()
                .position(|(_, enhanced)| *enhanced == first.is_enhanced());
            if let Some(taken) = taken {
                spacing.remove(taken);
            }
        }

        let (mut picks, mut own) = (picks.into_iter(), own.into_iter());
        let rest = spacing
            .into_iter()
            .filter_map(|(_, enhanced)| if enhanced { picks.next() } else { own.next() });
        *ctx.tracks = first.into_iter().chain(rest).collect();
    }

    /// Takes the recommendations out again, leaving the playlist in its order.
    /// One that is playing plays on.
    pub fn remove_recommendations(&mut self) -> Result<(), Error> {
        let playing = self.current_track(|track| track.uid.clone());
        let ctx = self.get_context_mut(ContextType::Default)?;
        ctx.restore_order();
        ctx.enhanced = false;
        ctx.metadata.remove(ENHANCED_CONTEXT);

        let own_before = ctx
            .tracks
            .iter()
            .position(|track| track.uid == playing)
            .map(|position| {
                let before = ctx.tracks[..position].iter();
                before.filter(|track| !track.is_enhanced()).count()
            });
        ctx.tracks.retain(|track| !track.is_enhanced());
        for (index, track) in ctx.tracks.iter_mut().enumerate() {
            track.set_context_index(index);
        }

        let player = self.player_mut();
        player.context_metadata.remove(ENHANCED_CONTEXT);
        if let Some(url) = player.context_url.strip_suffix(LENS) {
            player.context_url = url.to_string();
        }
        // What follows a playing recommendation is the playlist's track after it.
        if let (Some(own_before), Some(track)) = (own_before, player.track.as_mut()) {
            let index = if track.is_enhanced() {
                own_before.saturating_sub(1)
            } else {
                own_before
            };
            track.set_context_index(index);
        }
        Ok(())
    }

    /// Drops one recommendation, the one with `uid`, from what plays next.
    pub fn dismiss_recommendation(&mut self, uid: &str) -> Result<(), Error> {
        let ctx = self.get_context_mut(ContextType::Default)?;
        let position = ctx
            .tracks
            .iter()
            .position(|track| track.uid == uid && track.is_enhanced())
            .ok_or(StateError::CanNotFindTrackInContext(None, ctx.tracks.len()))?;
        ctx.tracks.remove(position);
        if position < ctx.index.track as usize {
            ctx.index.track -= 1;
        }
        let next_tracks = &mut self.player_mut().next_tracks;
        let waiting = next_tracks.len();
        next_tracks.retain(|track| track.uid != uid);
        if next_tracks.len() < waiting {
            self.fill_up_next_tracks()?;
        }
        self.update_restrictions();
        Ok(())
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

    const PLAYLIST: &str = "spotify:playlist:37i9dQZF1DXcBWIGoYBM5M";
    const OWN: usize = 90;

    fn uri(index: usize) -> String {
        format!("spotify:track:{index:022}")
    }

    /// `OWN` tracks, a recommendation from 1000 on after every third.
    fn enhanced() -> Context {
        let mut tracks = Vec::new();
        for index in 0..OWN {
            tracks.push((index, None));
            if index % 3 == 2 {
                tracks.push((1000 + index / 3, Some("enhanced_recommendation")));
            }
        }
        let tracks = tracks
            .into_iter()
            .enumerate()
            .map(|(slot, (index, provider))| ContextTrack {
                uri: Some(uri(index)),
                uid: Some(format!("{index:04x}")),
                metadata: [
                    provider.map(|provider| ("provider".into(), provider.into())),
                    Some((DISTRIBUTION.into(), format!("d({slot}.0)"))),
                ]
                .into_iter()
                .flatten()
                .collect(),
                ..Default::default()
            })
            .collect();
        Context {
            uri: Some(PLAYLIST.into()),
            url: Some(format!("context://{}", through_lens(PLAYLIST))),
            metadata: HashMap::from([(ENHANCED_CONTEXT.into(), "true".into())]),
            pages: vec![ContextPage {
                tracks,
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    fn playing(position: usize) -> ConnectState {
        let session = Session::new(SessionConfig::default(), None);
        let mut state = ConnectState::new(ConnectConfig::default(), &session);
        state
            .update_context(enhanced(), ContextType::Default)
            .unwrap();
        state.set_active_context(ContextType::Default);
        state.set_current_track(position).unwrap();
        state.reset_playback_to_position(Some(position)).unwrap();
        state.set_shuffle(true);
        state.set_smart_shuffle(true);
        state.shuffle_new().unwrap();
        state
    }

    fn next_uris(state: &ConnectState) -> Vec<String> {
        let next = state.player().next_tracks.iter();
        next.map(|track| track.uri.clone()).collect()
    }

    fn own_from(first: usize) -> Vec<String> {
        (first..OWN).take(80).map(uri).collect()
    }

    #[test]
    fn only_playlists_and_liked_songs_have_recommendations() {
        assert_eq!(enhanced_playlist(PLAYLIST), Some(PLAYLIST));
        for liked in ["spotify:user:alice:collection", "spotify:collection:tracks"] {
            assert_eq!(enhanced_playlist(liked), Some(LIKED_SONGS_PLAYLIST));
        }
        for other in [
            "spotify:album:4aawyAB9vmqN3uQ7FjRGTy",
            "spotify:artist:0gxyHStUsqpMadRV0Di1Qt",
            "spotify:station:playlist:37i9dQZF1DXcBWIGoYBM5M",
            "",
        ] {
            assert_eq!(enhanced_playlist(other), None, "{other}");
        }
    }

    #[test]
    fn the_mode_is_read_as_clients_send_it() {
        let modes = |mode: &str| HashMap::from([(MODE.to_string(), mode.to_string())]);
        assert_eq!(mode(&modes("RECOMMENDATION")), Some(true));
        assert_eq!(mode(&modes("NONE")), Some(false));
        assert_eq!(mode(&HashMap::new()), None);
    }

    #[tokio::test]
    async fn recommendations_keep_their_provider_and_their_spacing() {
        let state = playing(4);
        assert!(state.smart_shuffle() && state.is_enhanced());
        assert_eq!(state.player().track.uri, uri(3), "the song plays on");

        let next = &state.player().next_tracks;
        let picks: Vec<_> = next
            .iter()
            .enumerate()
            .filter(|(_, track)| track.provider == "enhanced_recommendation")
            .map(|(position, _)| position)
            .collect();
        assert_eq!(picks[0], 2, "after the current track and two more");
        assert!(picks.windows(2).all(|pair| pair[1] - pair[0] == 4));
        assert_ne!(next[0].uri, uri(0), "shuffled");
        assert!(!next_uris(&state).contains(&uri(3)), "not played twice");
    }

    #[tokio::test]
    async fn a_playlist_index_skips_the_recommendations() {
        let session = Session::new(SessionConfig::default(), None);
        let mut state = ConnectState::new(ConnectConfig::default(), &session);
        assert_eq!(state.own_track_position(3), 3);
        state
            .update_context(enhanced(), ContextType::Default)
            .unwrap();
        assert_eq!(state.own_track_position(3), 4);
        let mut plain = enhanced();
        plain.url = Some(format!("context://{PLAYLIST}"));
        state.update_context(plain, ContextType::Default).unwrap();
        assert_eq!(state.own_track_position(3), 3);
    }

    #[tokio::test]
    async fn turning_it_off_leaves_the_playlist_and_the_queue() {
        let mut state = playing(4);
        state.add_to_queue(
            ProvidedTrack {
                uri: uri(5000),
                ..Default::default()
            },
            true,
        );
        state.set_smart_shuffle(false);
        state.remove_recommendations().unwrap();
        state.handle_shuffle(false).unwrap();

        assert!(!state.smart_shuffle() && !state.is_enhanced());
        assert_eq!(state.player().track.uri, uri(3));
        let next = next_uris(&state);
        assert_eq!(next[0], uri(5000), "queued by hand");
        assert_eq!(next[1..], own_from(4)[..79]);
        assert_eq!(state.player().context_url, format!("context://{PLAYLIST}"));
        assert!(state.player().context_metadata.is_empty());
    }

    #[tokio::test]
    async fn a_playing_recommendation_outlasts_turning_it_off() {
        // the recommendation after the playlist's sixth track
        let mut state = playing(7);
        assert_eq!(state.player().track.uri, uri(1001));
        state.set_smart_shuffle(false);
        state.remove_recommendations().unwrap();
        state.handle_shuffle(false).unwrap();
        assert_eq!(state.player().track.uri, uri(1001));
        assert_eq!(next_uris(&state), own_from(6));

        let mut state = playing(7);
        state.remove_recommendations().unwrap();
        state.handle_shuffle(true).unwrap();
        assert_eq!(state.player().track.uri, uri(1001));
        assert!(
            state
                .player()
                .next_tracks
                .iter()
                .all(|track| !track.is_enhanced())
        );
    }

    #[tokio::test]
    async fn a_dismissed_recommendation_does_not_play() {
        let mut state = playing(4);
        let pick = state.player().next_tracks[2].clone();
        let following = state.player().next_tracks[3].uri.clone();
        state.dismiss_recommendation(&pick.uid).unwrap();
        assert_eq!(state.player().next_tracks[2].uri, following);
        let mut played = Vec::new();
        while state.next_track().unwrap().is_some() {
            played.push(state.player().track.uri.clone());
        }
        assert!(!played.contains(&pick.uri));
        assert_eq!(played.len(), OWN + OWN / 3 - 2, "all the others, once");

        let mut state = playing(4);
        let own = state.player().next_tracks[0].uid.clone();
        assert!(state.dismiss_recommendation(&own).is_err());
    }
}
