use crate::{
    core::{Error, Session},
    protocol::{
        autoplay_context_request::AutoplayContextRequest, context::Context,
        transfer_state::TransferState,
    },
    state::{
        ConnectState,
        context::ContextType,
        smart_shuffle::{enhanced_playlist, through_lens},
    },
};
use std::{
    cmp::PartialEq,
    collections::{HashMap, VecDeque},
    fmt::{Display, Formatter},
    hash::Hash,
    time::Duration,
};
use thiserror::Error as ThisError;
use tokio::time::Instant;

#[derive(Debug, Clone, Hash, PartialEq, Eq)]
enum Resolve {
    Uri(String),
    Context(Context),
}

#[derive(Debug, Clone, Hash, PartialEq, Eq)]
pub(super) enum ContextAction {
    Append,
    Replace,
}

#[derive(Debug, Clone, Hash, PartialEq, Eq)]
pub(super) struct ResolveContext {
    resolve: Resolve,
    fallback: Option<String>,
    update: ContextType,
    action: ContextAction,
    /// Started by the listener rather than restored, so a session like DJ's
    /// begins with a set it hasn't played yet, and Smart Shuffle with new
    /// recommendations.
    fresh: bool,
    /// Read through Smart Shuffle's lens, where the context allows it.
    enhanced: bool,
}

impl ResolveContext {
    pub fn append_context(uri: impl Into<String>) -> Self {
        Self {
            resolve: Resolve::Uri(uri.into()),
            fallback: None,
            update: ContextType::Default,
            action: ContextAction::Append,
            fresh: false,
            enhanced: false,
        }
    }

    pub fn starting_fresh(mut self, fresh: bool) -> Self {
        self.fresh = fresh;
        self
    }

    pub fn enhanced(mut self, enhanced: bool) -> Self {
        self.enhanced = enhanced;
        self
    }

    pub fn from_uri(
        uri: impl Into<String>,
        fallback: impl Into<String>,
        update: ContextType,
        action: ContextAction,
    ) -> Self {
        let fallback_uri = fallback.into();
        Self {
            resolve: Resolve::Uri(uri.into()),
            fallback: (!fallback_uri.is_empty()).then_some(fallback_uri),
            update,
            action,
            fresh: false,
            enhanced: false,
        }
    }

    pub fn from_context(context: Context, update: ContextType, action: ContextAction) -> Self {
        Self {
            resolve: Resolve::Context(context),
            fallback: None,
            update,
            action,
            fresh: false,
            enhanced: false,
        }
    }

    /// the uri which should be used to resolve the context, might not be the context uri
    fn resolve_uri(&self) -> Option<&str> {
        // it's important to call this always, or at least for every ResolveContext
        // otherwise we might not even check if we need to fallback and just use the fallback uri
        match self.resolve {
            Resolve::Uri(ref uri) => ConnectState::valid_resolve_uri(uri),
            Resolve::Context(ref ctx) => {
                ConnectState::find_valid_uri(ctx.uri.as_deref(), ctx.pages.first())
            }
        }
        .or(self.fallback.as_deref())
    }

    /// the actual context uri
    fn context_uri(&self) -> &str {
        match self.resolve {
            Resolve::Uri(ref uri) => uri,
            Resolve::Context(ref ctx) => ctx.uri.as_deref().unwrap_or_default(),
        }
    }
}

impl Display for ResolveContext {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "resolve_uri: <{:?}>, context_uri: <{}>, update: <{:?}>",
            self.resolve_uri(),
            self.context_uri(),
            self.update,
        )
    }
}

#[derive(Debug, ThisError)]
enum ContextResolverError {
    #[error("no next context to resolve")]
    NoNext,
    #[error("tried appending context with {0} pages")]
    UnexpectedPagesSize(usize),
    #[error("tried resolving not allowed context: {0:?}")]
    NotAllowedContext(String),
}

impl From<ContextResolverError> for Error {
    fn from(value: ContextResolverError) -> Self {
        Error::failed_precondition(value)
    }
}

pub struct ContextResolver {
    session: Session,
    queue: VecDeque<ResolveContext>,
    unavailable_contexts: HashMap<ResolveContext, Instant>,
}

/// Names the session a DJ context draws its tracks from.
pub(crate) const LEXICON_CONTEXT_URL: &str = "lexicon_context_url";

// time after which an unavailable context is retried
const RETRY_UNAVAILABLE: Duration = Duration::from_secs(3600);

impl ContextResolver {
    pub fn pending(&self) -> VecDeque<ResolveContext> {
        self.queue.clone()
    }

    pub fn restore_pending(&mut self, pending: VecDeque<ResolveContext>) {
        self.queue = pending;
        self.unavailable_contexts.clear();
    }

    pub fn new(session: Session) -> Self {
        Self {
            session,
            queue: VecDeque::new(),
            unavailable_contexts: HashMap::new(),
        }
    }

    pub fn add(&mut self, resolve: ResolveContext) {
        let last_try = self
            .unavailable_contexts
            .get(&resolve)
            .map(Instant::elapsed);

        let last_try = if matches!(last_try, Some(last_try) if last_try > RETRY_UNAVAILABLE) {
            let _ = self.unavailable_contexts.remove(&resolve);
            debug!(
                "context was requested {}s ago, trying again to resolve the requested context",
                last_try.expect("checked by condition").as_secs()
            );
            None
        } else {
            last_try
        };

        if last_try.is_some() {
            debug!("tried loading unavailable context: {resolve}");
            return;
        } else if self.queue.contains(&resolve) {
            debug!("update for {resolve} is already added");
            return;
        } else {
            trace!(
                "added {} to resolver queue",
                resolve.resolve_uri().unwrap_or(resolve.context_uri())
            )
        }

        self.queue.push_back(resolve)
    }

    pub fn add_list(&mut self, resolve: Vec<ResolveContext>) {
        for resolve in resolve {
            self.add(resolve)
        }
    }

    pub fn remove_used_and_invalid(&mut self) {
        if let Some((_, _, remove)) = self.find_next() {
            let _ = self.queue.drain(0..remove); // remove invalid
        }
        self.queue.pop_front(); // remove used
    }

    pub fn clear(&mut self) {
        self.queue = VecDeque::new()
    }

    fn find_next(&self) -> Option<(&ResolveContext, &str, usize)> {
        for idx in 0..self.queue.len() {
            let next = self.queue.get(idx)?;
            match next.resolve_uri() {
                None => {
                    warn!("skipped {idx} because of invalid resolve_uri: {next}");
                    continue;
                }
                Some(uri) => return Some((next, uri, idx)),
            }
        }
        None
    }

    /// Whether the next context is to be read through Smart Shuffle's lens.
    pub fn next_is_enhanced(&self) -> bool {
        self.find_next().is_some_and(|(next, _, _)| next.enhanced)
    }

    /// Drops the contexts still to be read through Smart Shuffle's lens.
    pub fn remove_enhanced(&mut self) {
        self.queue.retain(|resolve| !resolve.enhanced)
    }

    pub fn has_next(&self) -> bool {
        self.find_next().is_some()
    }

    pub async fn get_next_context(
        &self,
        recent_track_uri: impl Fn() -> Vec<String>,
    ) -> Result<Context, Error> {
        let (next, resolve_uri, _) = self.find_next().ok_or(ContextResolverError::NoNext)?;

        match next.update {
            ContextType::Default => {
                if let Some(ctx) = self.get_enhanced_context(next).await {
                    return Ok(ctx);
                }

                let mut ctx = if resolve_uri.starts_with("hm://") {
                    // the next page of a context that streams in pages
                    self.session
                        .spclient()
                        .get_context_page(resolve_uri)
                        .await
                        .map(|page| Context {
                            pages: vec![page],
                            ..Default::default()
                        })
                } else {
                    self.session.spclient().get_context(resolve_uri).await
                };
                // DJ resolves to an empty shell naming the session that holds its tracks.
                let session = ctx
                    .as_ref()
                    .ok()
                    .filter(|shell| shell.pages.iter().all(|page| page.tracks.is_empty()))
                    .and_then(|shell| {
                        let session = shell.metadata.get(LEXICON_CONTEXT_URL)?;
                        Some((session.clone(), shell.metadata.clone()))
                    });
                if let Some((session, shell_metadata)) = session {
                    debug!("resolving {resolve_uri} through its session {session}");
                    ctx = self.session.spclient().get_context_url(&session).await;
                    // The session holds every set since it began, and nothing tells which
                    // were heard, so a fresh start asks for a new set, as "Let DJ pick" does.
                    let new_set = ctx
                        .as_ref()
                        .ok()
                        .filter(|_| next.fresh)
                        .and_then(|ctx| ctx.pages.last()?.next_page_url.clone());
                    if let Some(new_set) = new_set {
                        match self.session.spclient().get_context_page(&new_set).await {
                            Ok(page) => {
                                if let Ok(ctx) = ctx.as_mut() {
                                    ctx.pages = vec![page];
                                }
                            }
                            Err(e) => {
                                warn!("no new set for {resolve_uri}, resuming its session: {e}")
                            }
                        }
                    }
                    if let Ok(ctx) = ctx.as_mut() {
                        for (key, value) in shell_metadata {
                            ctx.metadata.entry(key).or_insert(value);
                        }
                    }
                }
                if let Ok(ctx) = ctx.as_mut() {
                    ctx.uri = Some(next.context_uri().to_string());
                    ctx.url = ctx.uri.as_ref().map(|s| format!("context://{s}"));
                }

                ctx
            }
            ContextType::Autoplay => {
                if resolve_uri.contains("spotify:show:") || resolve_uri.contains("spotify:episode:")
                {
                    // autoplay is not supported for podcasts
                    Err(ContextResolverError::NotAllowedContext(
                        resolve_uri.to_string(),
                    ))?
                }

                let request = AutoplayContextRequest {
                    context_uri: Some(resolve_uri.to_string()),
                    recent_track_uri: recent_track_uri(),
                    ..Default::default()
                };
                self.session.spclient().get_autoplay_context(&request).await
            }
        }
    }

    /// The context with Spotify's recommendations mixed in, or `None` to read it
    /// as it is.
    async fn get_enhanced_context(&self, next: &ResolveContext) -> Option<Context> {
        let uri = next.context_uri();
        let playlist = next.enhanced.then(|| enhanced_playlist(uri)).flatten()?;
        let spclient = self.session.spclient();

        if next.fresh {
            if let Err(why) = spclient.reset_recommendations(playlist).await {
                debug!("no new recommendations for {uri}, keeping the last ones: {why}");
            }
        }

        match spclient.get_context(&through_lens(playlist)).await {
            Ok(mut ctx) if ctx.pages.iter().any(|page| !page.tracks.is_empty()) => {
                ctx.uri = Some(uri.to_string());
                ctx.url = Some(format!("context://{}", through_lens(uri)));
                Some(ctx)
            }
            Ok(_) => {
                warn!("Smart Shuffle has nothing for {uri}");
                None
            }
            Err(why) => {
                warn!("Smart Shuffle can't read {uri}: {why}");
                None
            }
        }
    }

    pub fn mark_next_unavailable(&mut self) {
        if let Some((next, _, _)) = self.find_next() {
            self.unavailable_contexts
                .insert(next.clone(), Instant::now());
        }
    }

    pub fn apply_next_context(
        &self,
        state: &mut ConnectState,
        mut context: Context,
    ) -> Result<Option<Vec<ResolveContext>>, Error> {
        let (next, _, _) = self.find_next().ok_or(ContextResolverError::NoNext)?;

        let remaining = match next.action {
            ContextAction::Append if context.pages.len() == 1 => state
                .fill_context_from_page(context.pages.remove(0))
                .map(|_| None),
            ContextAction::Replace => {
                let remaining = state.update_context(context, next.update);
                if let Resolve::Context(ref ctx) = next.resolve {
                    state.merge_context(ctx.pages.clone().pop());
                }

                remaining
            }
            ContextAction::Append => {
                warn!("unexpected page size: {context:#?}");
                Err(ContextResolverError::UnexpectedPagesSize(context.pages.len()).into())
            }
        }?;

        Ok(remaining.map(|remaining| {
            remaining
                .into_iter()
                .map(ResolveContext::append_context)
                .collect::<Vec<_>>()
        }))
    }

    pub fn try_finish(
        &self,
        state: &mut ConnectState,
        transfer_state: &mut Option<TransferState>,
    ) -> bool {
        let (next, _, _) = match self.find_next() {
            None => return false,
            Some(next) => next,
        };

        // when there is only one update type, we are the last of our kind, so we should update the state
        if self
            .queue
            .iter()
            .filter(|resolve| resolve.update == next.update)
            .count()
            != 1
        {
            return false;
        }

        match (next.update, state.active_context) {
            (ContextType::Default, ContextType::Default) | (ContextType::Autoplay, _) => {
                debug!(
                    "last item of type <{:?}>, finishing state setup",
                    next.update
                );
            }
            (ContextType::Default, _) => {
                debug!("skipped finishing default, because it isn't the active context");
                return false;
            }
        }

        let active_ctx = state.get_context(state.active_context);
        let res = if let Some(transfer_state) = transfer_state.take() {
            state.finish_transfer(transfer_state)
        } else if state.shuffling_context() && next.update == ContextType::Default {
            state.shuffle_new()
        } else if matches!(active_ctx, Ok(ctx) if ctx.index.track == 0) {
            // has context, and context is not touched
            // when the index is not zero, the next index was already evaluated elsewhere
            let ctx = active_ctx.expect("checked by precondition");
            let idx = ConnectState::find_index_in_context(ctx, |t| {
                state.current_track(|c| t.uri == c.uri)
            })
            .ok();

            state.reset_playback_to_position(idx)
        } else {
            state.fill_up_next_tracks()
        };

        if let Err(why) = res {
            error!("setup of state failed: {why}, last used resolve {next:#?}")
        }

        state.update_restrictions();
        state.update_queue_revision();

        true
    }
}
