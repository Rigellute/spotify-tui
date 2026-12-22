use crate::app::{
  ActiveBlock, AlbumTableContext, App, Artist, ArtistBlock, EpisodeTableContext, RouteId,
  ScrollableResultPages, SelectedAlbum, SelectedFullAlbum, SelectedFullShow, SelectedShow,
  TrackTableContext,
};
use crate::auth::get_token;
use crate::config::ClientConfig;
use anyhow::anyhow;
use chrono::TimeDelta;
use rspotify::{
  clients::{BaseClient, OAuthClient},
  http::HttpError,
  model::{
    album::SimplifiedAlbum,
    artist::FullArtist,
    enums::{AdditionalType, AlbumType, Country, Market, RepeatState, SearchType},
    idtypes::{AlbumId, ArtistId, Id, LibraryId, PlayableId, PlaylistId, ShowId, TrackId},
    page::Page,
    playlist::{PlaylistItem, SimplifiedPlaylist},
    recommend::Recommendations,
    search::SearchResult,
    show::SimplifiedShow,
    track::FullTrack,
    PlayableItem,
  },
  AuthCodeSpotify, ClientError, ClientResult, Token,
};
use serde_json::{json, Map, Value};
use std::{
  cmp::min,
  collections::HashMap,
  sync::Arc,
  time::{Duration, Instant, SystemTime},
};
use tokio::sync::Mutex;
use tokio::{join, try_join};

// The most that Spotify accepts for each request
const MAX_SEARCH_LIMIT: u32 = 10;
const MAX_LIBRARY_URIS: usize = 40;

#[derive(Debug)]
pub enum IoEvent {
  GetCurrentPlayback,
  RefreshAuthentication,
  GetPlaylists,
  GetDevices,
  GetSearchResults(String, Option<Country>),
  SetTracksToTable(Vec<FullTrack>),
  GetMadeForYouPlaylistTracks(PlaylistId<'static>, u32),
  GetPlaylistTracks(PlaylistId<'static>, u32),
  GetCurrentSavedTracks(Option<u32>),
  StartPlayback(Option<String>, Option<Vec<String>>, Option<usize>),
  UpdateSearchLimits(u32, u32),
  Seek(u32),
  NextTrack,
  PreviousTrack,
  Shuffle(bool),
  Repeat(RepeatState),
  PausePlayback,
  ChangeVolume(u8),
  GetArtist(ArtistId<'static>, String, Option<Country>),
  GetAlbumTracks(Box<SimplifiedAlbum>),
  GetRecommendationsForSeed(
    Option<Vec<ArtistId<'static>>>,
    Option<Vec<TrackId<'static>>>,
    Box<Option<FullTrack>>,
    Option<Country>,
  ),
  GetCurrentUserSavedAlbums(Option<u32>),
  CurrentUserSavedAlbumsContains(Vec<AlbumId<'static>>),
  CurrentUserSavedAlbumDelete(AlbumId<'static>),
  CurrentUserSavedAlbumAdd(AlbumId<'static>),
  UserUnfollowArtists(Vec<ArtistId<'static>>),
  UserFollowArtists(Vec<ArtistId<'static>>),
  UserFollowPlaylist(PlaylistId<'static>),
  UserUnfollowPlaylist(PlaylistId<'static>),
  MadeForYouSearchAndAdd(String, Option<Country>),
  GetAudioAnalysis(TrackId<'static>),
  GetUser,
  ToggleSaveTrack(TrackId<'static>),
  GetRecommendationsForTrackId(TrackId<'static>, Option<Country>),
  GetRecentlyPlayed,
  GetFollowedArtists(Option<ArtistId<'static>>),
  SetArtistsToTable(Vec<FullArtist>),
  UserArtistFollowCheck(Vec<ArtistId<'static>>),
  GetAlbum(AlbumId<'static>),
  TransferPlaybackToDevice(String),
  GetAlbumForTrack(TrackId<'static>),
  CurrentUserSavedTracksContains(Vec<TrackId<'static>>),
  GetCurrentUserSavedShows(Option<u32>),
  CurrentUserSavedShowsContains(Vec<ShowId<'static>>),
  CurrentUserSavedShowDelete(ShowId<'static>),
  CurrentUserSavedShowAdd(ShowId<'static>),
  GetShowEpisodes(Box<SimplifiedShow>),
  GetShow(ShowId<'static>),
  GetCurrentShowEpisodes(ShowId<'static>, Option<u32>),
  AddItemToQueue(PlayableId<'static>),
}

pub fn get_token_expiry(token: &Token) -> SystemTime {
  match token.expires_at {
    // Set 10 seconds early
    Some(expires_at) => SystemTime::from(expires_at) - Duration::from_secs(10),
    None => SystemTime::now(),
  }
}

/// Get the uris to start playing a list of tracks, and the position of the selected one in it.
/// Local files don't have an id, so they are skipped.
pub fn get_playable_uris<'a>(
  track_ids: impl Iterator<Item = &'a Option<TrackId<'static>>>,
  selected_index: usize,
) -> (Vec<String>, usize) {
  let mut uris = vec![];
  let mut offset = 0;
  for (i, track_id) in track_ids.enumerate() {
    if let Some(track_id) = track_id {
      uris.push(track_id.uri());
      if i < selected_index {
        offset += 1;
      }
    }
  }
  (uris, offset)
}

/// rspotify errors only have the status code, so get the message that Spotify sent with it
async fn get_api_error(e: ClientError) -> anyhow::Error {
  let response = match e {
    ClientError::Http(http_error) => match *http_error {
      HttpError::StatusCode(response) => response,
      http_error => return anyhow!(http_error),
    },
    e => return anyhow!(e),
  };

  let status = response.status().as_u16();
  match status {
    401 => anyhow!("Unauthorized request to API"),
    429 => match response
      .headers()
      .get("retry-after")
      .and_then(|seconds| seconds.to_str().ok())
    {
      Some(seconds) => anyhow!(
        "Exceeded API request limit - please wait {} seconds",
        seconds
      ),
      None => anyhow!("Exceeded API request limit"),
    },
    _ => {
      let body = response.json::<Value>().await.unwrap_or_default();
      match body["error"]["message"].as_str() {
        Some(message) => anyhow!("Spotify API error code {}: {}", status, message),
        None => anyhow!("Spotify API reported error code {}", status),
      }
    }
  }
}

/// Parse a page of playlists. Spotify may leave out `items` for the playlists of other users, and
/// rspotify panics without it.
fn parse_playlists(mut page: Value) -> ClientResult<Page<SimplifiedPlaylist>> {
  if let Some(playlists) = page["items"].as_array_mut() {
    for playlist in playlists.iter_mut().filter(|playlist| playlist.is_object()) {
      if playlist["items"].is_null() && playlist["tracks"].is_null() {
        playlist["items"] = json!({ "href": "", "total": 0 });
      }
    }
  }
  Ok(serde_json::from_value(page)?)
}

#[derive(Clone)]
pub struct Network<'a> {
  pub spotify: AuthCodeSpotify,
  large_search_limit: u32,
  small_search_limit: u32,
  pub client_config: ClientConfig,
  pub app: &'a Arc<Mutex<App>>,
}

impl<'a> Network<'a> {
  pub fn new(
    spotify: AuthCodeSpotify,
    client_config: ClientConfig,
    app: &'a Arc<Mutex<App>>,
  ) -> Self {
    Network {
      spotify,
      large_search_limit: 20,
      small_search_limit: 4,
      client_config,
      app,
    }
  }

  #[allow(clippy::cognitive_complexity)]
  pub async fn handle_network_event(&mut self, io_event: IoEvent) {
    match io_event {
      IoEvent::RefreshAuthentication => {
        self.refresh_authentication().await;
      }
      IoEvent::GetPlaylists => {
        self.get_current_user_playlists().await;
      }
      IoEvent::GetUser => {
        self.get_user().await;
      }
      IoEvent::GetDevices => {
        self.get_devices().await;
      }
      IoEvent::GetCurrentPlayback => {
        self.get_current_playback().await;
      }
      IoEvent::SetTracksToTable(full_tracks) => {
        self.set_tracks_to_table(full_tracks).await;
      }
      IoEvent::GetSearchResults(search_term, country) => {
        self.get_search_results(search_term, country).await;
      }
      IoEvent::GetMadeForYouPlaylistTracks(playlist_id, made_for_you_offset) => {
        self
          .get_made_for_you_playlist_tracks(playlist_id, made_for_you_offset)
          .await;
      }
      IoEvent::GetPlaylistTracks(playlist_id, playlist_offset) => {
        self.get_playlist_tracks(playlist_id, playlist_offset).await;
      }
      IoEvent::GetCurrentSavedTracks(offset) => {
        self.get_current_user_saved_tracks(offset).await;
      }
      IoEvent::StartPlayback(context_uri, uris, offset) => {
        self.start_playback(context_uri, uris, offset).await;
      }
      IoEvent::UpdateSearchLimits(large_search_limit, small_search_limit) => {
        self.large_search_limit = large_search_limit;
        self.small_search_limit = small_search_limit;
      }
      IoEvent::Seek(position_ms) => {
        self.seek(position_ms).await;
      }
      IoEvent::NextTrack => {
        self.next_track().await;
      }
      IoEvent::PreviousTrack => {
        self.previous_track().await;
      }
      IoEvent::Repeat(repeat_state) => {
        self.repeat(repeat_state).await;
      }
      IoEvent::PausePlayback => {
        self.pause_playback().await;
      }
      IoEvent::ChangeVolume(volume) => {
        self.change_volume(volume).await;
      }
      IoEvent::GetArtist(artist_id, input_artist_name, country) => {
        self.get_artist(artist_id, input_artist_name, country).await;
      }
      IoEvent::GetAlbumTracks(album) => {
        self.get_album_tracks(album).await;
      }
      IoEvent::GetRecommendationsForSeed(seed_artists, seed_tracks, first_track, country) => {
        self
          .get_recommendations_for_seed(seed_artists, seed_tracks, first_track, country)
          .await;
      }
      IoEvent::GetCurrentUserSavedAlbums(offset) => {
        self.get_current_user_saved_albums(offset).await;
      }
      IoEvent::CurrentUserSavedAlbumsContains(album_ids) => {
        self.current_user_saved_albums_contains(album_ids).await;
      }
      IoEvent::CurrentUserSavedAlbumDelete(album_id) => {
        self.current_user_saved_album_delete(album_id).await;
      }
      IoEvent::CurrentUserSavedAlbumAdd(album_id) => {
        self.current_user_saved_album_add(album_id).await;
      }
      IoEvent::UserUnfollowArtists(artist_ids) => {
        self.user_unfollow_artists(artist_ids).await;
      }
      IoEvent::UserFollowArtists(artist_ids) => {
        self.user_follow_artists(artist_ids).await;
      }
      IoEvent::UserFollowPlaylist(playlist_id) => {
        self.user_follow_playlist(playlist_id).await;
      }
      IoEvent::UserUnfollowPlaylist(playlist_id) => {
        self.user_unfollow_playlist(playlist_id).await;
      }
      IoEvent::MadeForYouSearchAndAdd(search_term, country) => {
        self.made_for_you_search_and_add(search_term, country).await;
      }
      IoEvent::GetAudioAnalysis(track_id) => {
        self.get_audio_analysis(track_id).await;
      }
      IoEvent::ToggleSaveTrack(track_id) => {
        self.toggle_save_track(track_id).await;
      }
      IoEvent::GetRecommendationsForTrackId(track_id, country) => {
        self
          .get_recommendations_for_track_id(track_id, country)
          .await;
      }
      IoEvent::GetRecentlyPlayed => {
        self.get_recently_played().await;
      }
      IoEvent::GetFollowedArtists(after) => {
        self.get_followed_artists(after).await;
      }
      IoEvent::SetArtistsToTable(full_artists) => {
        self.set_artists_to_table(full_artists).await;
      }
      IoEvent::UserArtistFollowCheck(artist_ids) => {
        self.user_artist_check_follow(artist_ids).await;
      }
      IoEvent::GetAlbum(album_id) => {
        self.get_album(album_id).await;
      }
      IoEvent::TransferPlaybackToDevice(device_id) => {
        self.transfert_playback_to_device(device_id).await;
      }
      IoEvent::GetAlbumForTrack(track_id) => {
        self.get_album_for_track(track_id).await;
      }
      IoEvent::Shuffle(shuffle_state) => {
        self.shuffle(shuffle_state).await;
      }
      IoEvent::CurrentUserSavedTracksContains(track_ids) => {
        self.current_user_saved_tracks_contains(track_ids).await;
      }
      IoEvent::GetCurrentUserSavedShows(offset) => {
        self.get_current_user_saved_shows(offset).await;
      }
      IoEvent::CurrentUserSavedShowsContains(show_ids) => {
        self.current_user_saved_shows_contains(show_ids).await;
      }
      IoEvent::CurrentUserSavedShowDelete(show_id) => {
        self.current_user_saved_shows_delete(show_id).await;
      }
      IoEvent::CurrentUserSavedShowAdd(show_id) => {
        self.current_user_saved_shows_add(show_id).await;
      }
      IoEvent::GetShowEpisodes(show) => {
        self.get_show_episodes(show).await;
      }
      IoEvent::GetShow(show_id) => {
        self.get_show(show_id).await;
      }
      IoEvent::GetCurrentShowEpisodes(show_id, offset) => {
        self.get_current_show_episodes(show_id, offset).await;
      }
      IoEvent::AddItemToQueue(item) => {
        self.add_item_to_queue(item).await;
      }
    };

    let mut app = self.app.lock().await;
    app.is_loading = false;
  }

  async fn handle_error(&mut self, e: anyhow::Error) {
    let e = match e.downcast::<ClientError>() {
      Ok(e) => get_api_error(e).await,
      Err(e) => e,
    };
    let mut app = self.app.lock().await;
    app.handle_error(e);
  }

  async fn library_contains(&self, ids: Vec<LibraryId<'static>>) -> ClientResult<Vec<bool>> {
    let mut is_saved_vec = vec![];
    for ids in ids.chunks(MAX_LIBRARY_URIS) {
      is_saved_vec.extend(self.spotify.library_contains(ids.to_vec()).await?);
    }
    Ok(is_saved_vec)
  }

  async fn search_playlists(
    &self,
    search_term: &str,
    market: Option<Market>,
    limit: u32,
  ) -> ClientResult<Page<SimplifiedPlaylist>> {
    let limit = min(limit, MAX_SEARCH_LIMIT).to_string();
    let mut params = HashMap::new();
    params.insert("q", search_term);
    params.insert("type", SearchType::Playlist.into());
    params.insert("limit", &limit);
    params.insert("offset", "0");
    if let Some(market) = market {
      params.insert("market", market.into());
    }

    let response = self.spotify.api_get("search", &params).await?;
    let mut result: Value = serde_json::from_str(&response)?;
    parse_playlists(result["playlists"].take())
  }

  async fn get_user(&mut self) {
    match self.spotify.current_user().await {
      Ok(user) => {
        let mut app = self.app.lock().await;
        app.user = Some(user);
      }
      Err(e) => {
        self.handle_error(anyhow!(e)).await;
      }
    }
  }

  async fn get_devices(&mut self) {
    if let Ok(result) = self.spotify.device().await {
      let mut app = self.app.lock().await;
      app.push_navigation_stack(RouteId::SelectedDevice, ActiveBlock::SelectDevice);
      if !result.is_empty() {
        app.devices = Some(result);
        // Select the first device in the list
        app.selected_device_index = Some(0);
      }
    }
  }

  async fn get_current_playback(&mut self) {
    let context = self
      .spotify
      .current_playback(
        None,
        Some(&[AdditionalType::Episode, AdditionalType::Track]),
      )
      .await;

    match context {
      Ok(Some(mut c)) => {
        // Items that rspotify can't parse are shown as nothing playing
        c.item = c.item.filter(|item| !item.is_unknown());

        let mut app = self.app.lock().await;
        app.current_playback_context = Some(c.clone());
        app.instant_since_last_current_playback_poll = Instant::now();

        if let Some(item) = c.item {
          match item {
            PlayableItem::Track(track) => {
              if let Some(track_id) = track.id {
                app.dispatch(IoEvent::CurrentUserSavedTracksContains(vec![track_id]));
              };
            }
            PlayableItem::Episode(_episode) => { /*should map this to following the podcast show*/ }
            PlayableItem::Unknown(_) => {}
          }
        };
      }
      Ok(None) => {
        let mut app = self.app.lock().await;
        app.instant_since_last_current_playback_poll = Instant::now();
      }
      Err(e) => {
        self.handle_error(anyhow!(e)).await;
      }
    }

    let mut app = self.app.lock().await;
    app.seek_ms.take();
    app.is_fetching_current_playback = false;
  }

  async fn current_user_saved_tracks_contains(&mut self, ids: Vec<TrackId<'static>>) {
    match self
      .library_contains(ids.iter().cloned().map(LibraryId::Track).collect())
      .await
    {
      Ok(is_saved_vec) => {
        let mut app = self.app.lock().await;
        for (i, id) in ids.iter().enumerate() {
          if let Some(is_liked) = is_saved_vec.get(i) {
            if *is_liked {
              app.liked_song_ids_set.insert(id.clone());
            } else {
              // The song is not liked, so check if it should be removed
              if app.liked_song_ids_set.contains(id) {
                app.liked_song_ids_set.remove(id);
              }
            }
          };
        }
      }
      Err(e) => {
        self.handle_error(anyhow!(e)).await;
      }
    }
  }

  async fn get_playlist_tracks(&mut self, playlist_id: PlaylistId<'static>, playlist_offset: u32) {
    if let Ok(playlist_tracks) = self
      .spotify
      .playlist_items_manual(
        playlist_id,
        None,
        None,
        Some(self.large_search_limit),
        Some(playlist_offset),
      )
      .await
    {
      self.set_playlist_tracks_to_table(&playlist_tracks).await;

      let mut app = self.app.lock().await;
      app.playlist_tracks = Some(playlist_tracks);
      app.push_navigation_stack(RouteId::TrackTable, ActiveBlock::TrackTable);
    };
  }

  async fn set_playlist_tracks_to_table(&mut self, playlist_track_page: &Page<PlaylistItem>) {
    self
      .set_tracks_to_table(
        playlist_track_page
          .items
          .clone()
          .into_iter()
          .filter_map(|item| match item.item {
            Some(PlayableItem::Track(track)) => Some(track),
            _ => None,
          })
          .collect::<Vec<FullTrack>>(),
      )
      .await;
  }

  async fn set_tracks_to_table(&mut self, tracks: Vec<FullTrack>) {
    let mut app = self.app.lock().await;
    app.track_table.tracks = tracks.clone();

    // Send this event round (don't block here)
    app.dispatch(IoEvent::CurrentUserSavedTracksContains(
      tracks
        .into_iter()
        .filter_map(|item| item.id)
        .collect::<Vec<TrackId<'static>>>(),
    ));
  }

  async fn set_artists_to_table(&mut self, artists: Vec<FullArtist>) {
    let mut app = self.app.lock().await;
    app.artists = artists;
  }

  async fn get_made_for_you_playlist_tracks(
    &mut self,
    playlist_id: PlaylistId<'static>,
    made_for_you_offset: u32,
  ) {
    if let Ok(made_for_you_tracks) = self
      .spotify
      .playlist_items_manual(
        playlist_id,
        None,
        None,
        Some(self.large_search_limit),
        Some(made_for_you_offset),
      )
      .await
    {
      self
        .set_playlist_tracks_to_table(&made_for_you_tracks)
        .await;

      let mut app = self.app.lock().await;
      app.made_for_you_tracks = Some(made_for_you_tracks);
      if app.get_current_route().id != RouteId::TrackTable {
        app.push_navigation_stack(RouteId::TrackTable, ActiveBlock::TrackTable);
      }
    }
  }

  async fn get_current_user_saved_shows(&mut self, offset: Option<u32>) {
    match self
      .spotify
      .get_saved_show_manual(Some(self.large_search_limit), offset)
      .await
    {
      Ok(saved_shows) => {
        // not to show a blank page
        if !saved_shows.items.is_empty() {
          let mut app = self.app.lock().await;
          app.library.saved_shows.add_pages(saved_shows);
        }
      }
      Err(e) => {
        self.handle_error(anyhow!(e)).await;
      }
    }
  }

  async fn current_user_saved_shows_contains(&mut self, show_ids: Vec<ShowId<'static>>) {
    if let Ok(are_followed) = self
      .library_contains(show_ids.iter().cloned().map(LibraryId::Show).collect())
      .await
    {
      let mut app = self.app.lock().await;
      show_ids.iter().enumerate().for_each(|(i, id)| {
        if are_followed[i] {
          app.saved_show_ids_set.insert(id.to_owned());
        } else {
          app.saved_show_ids_set.remove(id);
        }
      })
    }
  }

  async fn get_show_episodes(&mut self, show: Box<SimplifiedShow>) {
    match self
      .spotify
      .get_shows_episodes_manual(
        show.id.as_ref(),
        None,
        Some(self.large_search_limit),
        Some(0),
      )
      .await
    {
      Ok(episodes) => {
        if !episodes.items.is_empty() {
          let mut app = self.app.lock().await;
          app.library.show_episodes = ScrollableResultPages::new();
          app.library.show_episodes.add_pages(episodes);

          app.selected_show_simplified = Some(SelectedShow { show: *show });

          app.episode_table_context = EpisodeTableContext::Simplified;

          app.push_navigation_stack(RouteId::PodcastEpisodes, ActiveBlock::EpisodeTable);
        }
      }
      Err(e) => {
        self.handle_error(anyhow!(e)).await;
      }
    }
  }

  async fn get_show(&mut self, show_id: ShowId<'static>) {
    match self.spotify.get_a_show(show_id, None).await {
      Ok(show) => {
        let selected_show = SelectedFullShow { show };

        let mut app = self.app.lock().await;

        app.selected_show_full = Some(selected_show);

        app.episode_table_context = EpisodeTableContext::Full;
        app.push_navigation_stack(RouteId::PodcastEpisodes, ActiveBlock::EpisodeTable);
      }
      Err(e) => {
        self.handle_error(anyhow!(e)).await;
      }
    }
  }

  async fn get_current_show_episodes(&mut self, show_id: ShowId<'static>, offset: Option<u32>) {
    match self
      .spotify
      .get_shows_episodes_manual(show_id, None, Some(self.large_search_limit), offset)
      .await
    {
      Ok(episodes) => {
        if !episodes.items.is_empty() {
          let mut app = self.app.lock().await;
          app.library.show_episodes.add_pages(episodes);
        }
      }
      Err(e) => {
        self.handle_error(anyhow!(e)).await;
      }
    }
  }

  async fn get_search_results(&mut self, search_term: String, country: Option<Country>) {
    let market = country.map(Market::Country);
    let limit = min(self.small_search_limit, MAX_SEARCH_LIMIT);
    let search_track = self.spotify.search(
      &search_term,
      SearchType::Track,
      market,
      None,
      Some(limit),
      Some(0),
    );

    let search_artist = self.spotify.search(
      &search_term,
      SearchType::Artist,
      market,
      None,
      Some(limit),
      Some(0),
    );

    let search_album = self.spotify.search(
      &search_term,
      SearchType::Album,
      market,
      None,
      Some(limit),
      Some(0),
    );

    let search_playlist = self.search_playlists(&search_term, market, limit);

    let search_show = self.spotify.search(
      &search_term,
      SearchType::Show,
      market,
      None,
      Some(limit),
      Some(0),
    );

    // Run the futures concurrently
    match try_join!(
      search_track,
      search_artist,
      search_album,
      search_playlist,
      search_show
    ) {
      Ok((
        SearchResult::Tracks(track_results),
        SearchResult::Artists(artist_results),
        SearchResult::Albums(album_results),
        playlist_results,
        SearchResult::Shows(show_results),
      )) => {
        let mut app = self.app.lock().await;

        let artist_ids = artist_results
          .items
          .iter()
          .map(|item| item.id.to_owned())
          .collect();

        // Check if these artists are followed
        app.dispatch(IoEvent::UserArtistFollowCheck(artist_ids));

        let album_ids = album_results
          .items
          .iter()
          .filter_map(|album| album.id.to_owned())
          .collect();

        // Check if these albums are saved
        app.dispatch(IoEvent::CurrentUserSavedAlbumsContains(album_ids));

        let show_ids = show_results
          .items
          .iter()
          .map(|show| show.id.to_owned())
          .collect();

        // check if these shows are saved
        app.dispatch(IoEvent::CurrentUserSavedShowsContains(show_ids));

        app.search_results.tracks = Some(track_results);
        app.search_results.artists = Some(artist_results);
        app.search_results.albums = Some(album_results);
        app.search_results.playlists = Some(playlist_results);
        app.search_results.shows = Some(show_results);
      }
      Err(e) => {
        self.handle_error(anyhow!(e)).await;
      }
      _ => {}
    };
  }

  async fn get_current_user_saved_tracks(&mut self, offset: Option<u32>) {
    match self
      .spotify
      .current_user_saved_tracks_manual(None, Some(self.large_search_limit), offset)
      .await
    {
      Ok(saved_tracks) => {
        let mut app = self.app.lock().await;
        app.track_table.tracks = saved_tracks
          .items
          .clone()
          .into_iter()
          .map(|item| item.track)
          .collect::<Vec<FullTrack>>();

        saved_tracks.items.iter().for_each(|item| {
          if let Some(track_id) = &item.track.id {
            app.liked_song_ids_set.insert(track_id.clone());
          }
        });

        app.library.saved_tracks.add_pages(saved_tracks);
        app.track_table.context = Some(TrackTableContext::SavedTracks);
      }
      Err(e) => {
        self.handle_error(anyhow!(e)).await;
      }
    }
  }

  async fn start_playback(
    &mut self,
    context_uri: Option<String>,
    uris: Option<Vec<String>>,
    offset: Option<usize>,
  ) {
    let (uris, context_uri) = if context_uri.is_some() {
      (None, context_uri)
    } else if uris.is_some() {
      (uris, None)
    } else {
      (None, None)
    };

    // rspotify can only start artists, albums, playlists and shows as a context. Build the request
    // here to keep accepting any uri from the cli, like `spotify:user:<id>:collection`.
    let mut params = Map::new();
    if let Some(context_uri) = context_uri {
      params.insert("context_uri".to_string(), context_uri.into());
    }
    if let Some(uris) = uris {
      params.insert("uris".to_string(), uris.into());
    }
    if let Some(offset) = offset {
      params.insert("offset".to_string(), json!({ "position": offset }));
    }

    let result = match &self.client_config.device_id {
      Some(device_id) => {
        match self
          .spotify
          .api_put(
            &format!("me/player/play?device_id={}", device_id),
            &params.into(),
          )
          .await
        {
          Ok(_) => Ok(()),
          Err(e) => Err(anyhow!(e)),
        }
      }
      None => Err(anyhow!("No device_id selected")),
    };

    match result {
      Ok(()) => {
        let mut app = self.app.lock().await;
        app.song_progress_ms = 0;
        app.dispatch(IoEvent::GetCurrentPlayback);
      }
      Err(e) => {
        self.handle_error(e).await;
      }
    }
  }

  async fn seek(&mut self, position_ms: u32) {
    if let Some(device_id) = &self.client_config.device_id {
      match self
        .spotify
        .seek_track(TimeDelta::milliseconds(position_ms.into()), Some(device_id))
        .await
      {
        Ok(()) => {
          // Wait between seek and status query.
          // Without it, the Spotify API may return the old progress.
          tokio::time::sleep(Duration::from_millis(1000)).await;
          self.get_current_playback().await;
        }
        Err(e) => {
          self.handle_error(anyhow!(e)).await;
        }
      };
    }
  }

  async fn next_track(&mut self) {
    match self
      .spotify
      .next_track(self.client_config.device_id.as_deref())
      .await
    {
      Ok(()) => {
        self.get_current_playback().await;
      }
      Err(e) => {
        self.handle_error(anyhow!(e)).await;
      }
    };
  }

  async fn previous_track(&mut self) {
    match self
      .spotify
      .previous_track(self.client_config.device_id.as_deref())
      .await
    {
      Ok(()) => {
        self.get_current_playback().await;
      }
      Err(e) => {
        self.handle_error(anyhow!(e)).await;
      }
    };
  }

  async fn shuffle(&mut self, shuffle_state: bool) {
    match self
      .spotify
      .shuffle(!shuffle_state, self.client_config.device_id.as_deref())
      .await
    {
      Ok(()) => {
        // Update the UI eagerly (otherwise the UI will wait until the next 5 second interval
        // due to polling playback context)
        let mut app = self.app.lock().await;
        if let Some(current_playback_context) = &mut app.current_playback_context {
          current_playback_context.shuffle_state = !shuffle_state;
        };
      }
      Err(e) => {
        self.handle_error(anyhow!(e)).await;
      }
    };
  }

  async fn repeat(&mut self, repeat_state: RepeatState) {
    let next_repeat_state = match repeat_state {
      RepeatState::Off => RepeatState::Context,
      RepeatState::Context => RepeatState::Track,
      RepeatState::Track => RepeatState::Off,
    };
    match self
      .spotify
      .repeat(next_repeat_state, self.client_config.device_id.as_deref())
      .await
    {
      Ok(()) => {
        let mut app = self.app.lock().await;
        if let Some(current_playback_context) = &mut app.current_playback_context {
          current_playback_context.repeat_state = next_repeat_state;
        };
      }
      Err(e) => {
        self.handle_error(anyhow!(e)).await;
      }
    };
  }

  async fn pause_playback(&mut self) {
    match self
      .spotify
      .pause_playback(self.client_config.device_id.as_deref())
      .await
    {
      Ok(()) => {
        self.get_current_playback().await;
      }
      Err(e) => {
        self.handle_error(anyhow!(e)).await;
      }
    };
  }

  async fn change_volume(&mut self, volume_percent: u8) {
    match self
      .spotify
      .volume(volume_percent, self.client_config.device_id.as_deref())
      .await
    {
      Ok(()) => {
        let mut app = self.app.lock().await;
        if let Some(current_playback_context) = &mut app.current_playback_context {
          current_playback_context.device.volume_percent = Some(volume_percent.into());
        };
      }
      Err(e) => {
        self.handle_error(anyhow!(e)).await;
      }
    };
  }

  #[allow(deprecated)] // Top tracks and related artists
  async fn get_artist(
    &mut self,
    artist_id: ArtistId<'static>,
    input_artist_name: String,
    country: Option<Country>,
  ) {
    let albums = self.spotify.artist_albums_manual(
      artist_id.as_ref(),
      None::<AlbumType>,
      country.map(Market::Country),
      Some(self.large_search_limit),
      Some(0),
    );
    let artist_name = if input_artist_name.is_empty() {
      self
        .spotify
        .artist(artist_id.as_ref())
        .await
        .map(|full_artist| full_artist.name)
        .unwrap_or_default()
    } else {
      input_artist_name
    };
    let top_tracks = self.spotify.artist_top_tracks(
      artist_id.as_ref(),
      Some(Market::Country(country.unwrap_or(Country::UnitedStates))),
    );
    let related_artist = self.spotify.artist_related_artists(artist_id.as_ref());

    // Spotify doesn't offer every endpoint to every app, so show the parts that did load
    let (albums, top_tracks, related_artist) = join!(albums, top_tracks, related_artist);
    if albums.is_ok() || top_tracks.is_ok() || related_artist.is_ok() {
      let albums = albums.unwrap_or_default();
      let mut app = self.app.lock().await;

      app.dispatch(IoEvent::CurrentUserSavedAlbumsContains(
        albums
          .items
          .iter()
          .filter_map(|item| item.id.to_owned())
          .collect(),
      ));

      app.artist = Some(Artist {
        artist_name,
        albums,
        related_artists: related_artist.unwrap_or_default(),
        top_tracks: top_tracks.unwrap_or_default(),
        selected_album_index: 0,
        selected_related_artist_index: 0,
        selected_top_track_index: 0,
        artist_hovered_block: ArtistBlock::TopTracks,
        artist_selected_block: ArtistBlock::Empty,
      });
    }
  }

  async fn get_album_tracks(&mut self, album: Box<SimplifiedAlbum>) {
    if let Some(album_id) = &album.id {
      match self
        .spotify
        .album_track_manual(
          album_id.as_ref(),
          None,
          Some(self.large_search_limit),
          Some(0),
        )
        .await
      {
        Ok(tracks) => {
          let track_ids = tracks
            .items
            .iter()
            .filter_map(|item| item.id.clone())
            .collect::<Vec<TrackId<'static>>>();

          let mut app = self.app.lock().await;
          app.selected_album_simplified = Some(SelectedAlbum {
            album: *album,
            tracks,
            selected_index: 0,
          });

          app.album_table_context = AlbumTableContext::Simplified;
          app.push_navigation_stack(RouteId::AlbumTracks, ActiveBlock::AlbumTracks);
          app.dispatch(IoEvent::CurrentUserSavedTracksContains(track_ids));
        }
        Err(e) => {
          self.handle_error(anyhow!(e)).await;
        }
      }
    }
  }

  async fn get_recommendations_for_seed(
    &mut self,
    seed_artists: Option<Vec<ArtistId<'static>>>,
    seed_tracks: Option<Vec<TrackId<'static>>>,
    first_track: Box<Option<FullTrack>>,
    country: Option<Country>,
  ) {
    match self
      .spotify
      .recommendations(
        vec![],                        // attributes
        seed_artists,                  // artists
        None::<Vec<&str>>,             // genres
        seed_tracks,                   // tracks
        country.map(Market::Country),  // country
        Some(self.large_search_limit), // adjust playlist to screen size
      )
      .await
    {
      Ok(result) => {
        if let Some(mut recommended_tracks) = self.extract_recommended_tracks(&result).await {
          //custom first track
          if let Some(track) = *first_track {
            recommended_tracks.insert(0, track);
          }

          let track_ids = recommended_tracks
            .iter()
            .filter_map(|x| x.id.as_ref().map(|id| id.uri()))
            .collect::<Vec<String>>();

          self.set_tracks_to_table(recommended_tracks.clone()).await;

          let mut app = self.app.lock().await;
          app.recommended_tracks = recommended_tracks;
          app.track_table.context = Some(TrackTableContext::RecommendedTracks);

          if app.get_current_route().id != RouteId::Recommendations {
            app.push_navigation_stack(RouteId::Recommendations, ActiveBlock::TrackTable);
          };

          app.dispatch(IoEvent::StartPlayback(None, Some(track_ids), Some(0)));
        }
      }
      Err(e) => {
        self.handle_error(anyhow!(e)).await;
      }
    }
  }

  #[allow(deprecated)] // Several tracks
  async fn extract_recommended_tracks(
    &mut self,
    recommendations: &Recommendations,
  ) -> Option<Vec<FullTrack>> {
    let tracks = recommendations
      .clone()
      .tracks
      .into_iter()
      .filter_map(|item| item.id)
      .collect::<Vec<TrackId<'static>>>();
    if let Ok(result) = self.spotify.tracks(tracks, None).await {
      return Some(result);
    }

    None
  }

  async fn get_recommendations_for_track_id(
    &mut self,
    id: TrackId<'static>,
    country: Option<Country>,
  ) {
    if let Ok(track) = self.spotify.track(id, None).await {
      let track_id_list = track.id.as_ref().map(|id| vec![id.clone()]);
      self
        .get_recommendations_for_seed(None, track_id_list, Box::new(Some(track)), country)
        .await;
    }
  }

  async fn toggle_save_track(&mut self, track_id: TrackId<'static>) {
    match self
      .spotify
      .library_contains([LibraryId::Track(track_id.clone())])
      .await
    {
      Ok(saved) => {
        if saved.first() == Some(&true) {
          match self
            .spotify
            .library_remove([LibraryId::Track(track_id.clone())])
            .await
          {
            Ok(()) => {
              let mut app = self.app.lock().await;
              app.liked_song_ids_set.remove(&track_id);
            }
            Err(e) => {
              self.handle_error(anyhow!(e)).await;
            }
          }
        } else {
          match self
            .spotify
            .library_add([LibraryId::Track(track_id.clone())])
            .await
          {
            Ok(()) => {
              // TODO: This should ideally use the same logic as `self.current_user_saved_tracks_contains`
              let mut app = self.app.lock().await;
              app.liked_song_ids_set.insert(track_id);
            }
            Err(e) => {
              self.handle_error(anyhow!(e)).await;
            }
          }
        }
      }
      Err(e) => {
        self.handle_error(anyhow!(e)).await;
      }
    };
  }

  async fn get_followed_artists(&mut self, after: Option<ArtistId<'static>>) {
    match self
      .spotify
      .current_user_followed_artists(
        after.as_ref().map(|artist_id| artist_id.id()),
        Some(self.large_search_limit),
      )
      .await
    {
      Ok(saved_artists) => {
        let mut app = self.app.lock().await;
        app.artists = saved_artists.items.to_owned();
        app.library.saved_artists.add_pages(saved_artists);
      }
      Err(e) => {
        self.handle_error(anyhow!(e)).await;
      }
    };
  }

  async fn user_artist_check_follow(&mut self, artist_ids: Vec<ArtistId<'static>>) {
    if let Ok(are_followed) = self
      .library_contains(artist_ids.iter().cloned().map(LibraryId::Artist).collect())
      .await
    {
      let mut app = self.app.lock().await;
      artist_ids.iter().enumerate().for_each(|(i, id)| {
        if are_followed[i] {
          app.followed_artist_ids_set.insert(id.to_owned());
        } else {
          app.followed_artist_ids_set.remove(id);
        }
      });
    }
  }

  async fn get_current_user_saved_albums(&mut self, offset: Option<u32>) {
    match self
      .spotify
      .current_user_saved_albums_manual(None, Some(self.large_search_limit), offset)
      .await
    {
      Ok(saved_albums) => {
        // not to show a blank page
        if !saved_albums.items.is_empty() {
          let mut app = self.app.lock().await;
          app.library.saved_albums.add_pages(saved_albums);
        }
      }
      Err(e) => {
        self.handle_error(anyhow!(e)).await;
      }
    };
  }

  async fn current_user_saved_albums_contains(&mut self, album_ids: Vec<AlbumId<'static>>) {
    if let Ok(are_followed) = self
      .library_contains(album_ids.iter().cloned().map(LibraryId::Album).collect())
      .await
    {
      let mut app = self.app.lock().await;
      album_ids.iter().enumerate().for_each(|(i, id)| {
        if are_followed[i] {
          app.saved_album_ids_set.insert(id.to_owned());
        } else {
          app.saved_album_ids_set.remove(id);
        }
      });
    }
  }

  pub async fn current_user_saved_album_delete(&mut self, album_id: AlbumId<'static>) {
    match self
      .spotify
      .library_remove([LibraryId::Album(album_id.to_owned())])
      .await
    {
      Ok(_) => {
        self.get_current_user_saved_albums(None).await;
        let mut app = self.app.lock().await;
        app.saved_album_ids_set.remove(&album_id.to_owned());
      }
      Err(e) => {
        self.handle_error(anyhow!(e)).await;
      }
    };
  }

  async fn current_user_saved_album_add(&mut self, album_id: AlbumId<'static>) {
    match self
      .spotify
      .library_add([LibraryId::Album(album_id.to_owned())])
      .await
    {
      Ok(_) => {
        let mut app = self.app.lock().await;
        app.saved_album_ids_set.insert(album_id.to_owned());
      }
      Err(e) => self.handle_error(anyhow!(e)).await,
    }
  }

  async fn current_user_saved_shows_delete(&mut self, show_id: ShowId<'static>) {
    match self
      .spotify
      .library_remove([LibraryId::Show(show_id.to_owned())])
      .await
    {
      Ok(_) => {
        self.get_current_user_saved_shows(None).await;
        let mut app = self.app.lock().await;
        app.saved_show_ids_set.remove(&show_id.to_owned());
      }
      Err(e) => {
        self.handle_error(anyhow!(e)).await;
      }
    }
  }

  async fn current_user_saved_shows_add(&mut self, show_id: ShowId<'static>) {
    match self
      .spotify
      .library_add([LibraryId::Show(show_id.to_owned())])
      .await
    {
      Ok(_) => {
        self.get_current_user_saved_shows(None).await;
        let mut app = self.app.lock().await;
        app.saved_show_ids_set.insert(show_id.to_owned());
      }
      Err(e) => {
        self.handle_error(anyhow!(e)).await;
      }
    }
  }

  async fn user_unfollow_artists(&mut self, artist_ids: Vec<ArtistId<'static>>) {
    match self
      .spotify
      .library_remove(artist_ids.clone().into_iter().map(LibraryId::Artist))
      .await
    {
      Ok(_) => {
        self.get_followed_artists(None).await;
        let mut app = self.app.lock().await;
        artist_ids.iter().for_each(|id| {
          app.followed_artist_ids_set.remove(&id.to_owned());
        });
      }
      Err(e) => {
        self.handle_error(anyhow!(e)).await;
      }
    }
  }

  async fn user_follow_artists(&mut self, artist_ids: Vec<ArtistId<'static>>) {
    match self
      .spotify
      .library_add(artist_ids.clone().into_iter().map(LibraryId::Artist))
      .await
    {
      Ok(_) => {
        self.get_followed_artists(None).await;
        let mut app = self.app.lock().await;
        artist_ids.iter().for_each(|id| {
          app.followed_artist_ids_set.insert(id.to_owned());
        });
      }
      Err(e) => {
        self.handle_error(anyhow!(e)).await;
      }
    }
  }

  async fn user_follow_playlist(&mut self, playlist_id: PlaylistId<'static>) {
    match self
      .spotify
      .library_add([LibraryId::Playlist(playlist_id)])
      .await
    {
      Ok(_) => {
        self.get_current_user_playlists().await;
      }
      Err(e) => {
        self.handle_error(anyhow!(e)).await;
      }
    }
  }

  async fn user_unfollow_playlist(&mut self, playlist_id: PlaylistId<'static>) {
    match self
      .spotify
      .library_remove([LibraryId::Playlist(playlist_id)])
      .await
    {
      Ok(_) => {
        self.get_current_user_playlists().await;
      }
      Err(e) => {
        self.handle_error(anyhow!(e)).await;
      }
    }
  }

  async fn made_for_you_search_and_add(&mut self, search_string: String, country: Option<Country>) {
    const SPOTIFY_ID: &str = "spotify";

    match self
      .search_playlists(
        &search_string,
        country.map(Market::Country),
        self.large_search_limit,
      )
      .await
    {
      Ok(mut search_playlists) => {
        let mut filtered_playlists = search_playlists
          .items
          .iter()
          .filter(|playlist| playlist.owner.id.id() == SPOTIFY_ID && playlist.name == search_string)
          .map(|playlist| playlist.to_owned())
          .collect::<Vec<SimplifiedPlaylist>>();

        let mut app = self.app.lock().await;
        if !app.library.made_for_you_playlists.pages.is_empty() {
          app
            .library
            .made_for_you_playlists
            .get_mut_results(None)
            .unwrap()
            .items
            .append(&mut filtered_playlists);
        } else {
          search_playlists.items = filtered_playlists;
          app
            .library
            .made_for_you_playlists
            .add_pages(search_playlists);
        }
      }
      Err(e) => {
        self.handle_error(anyhow!(e)).await;
      }
    }
  }

  #[allow(deprecated)]
  async fn get_audio_analysis(&mut self, track_id: TrackId<'static>) {
    match self.spotify.track_analysis(track_id).await {
      Ok(result) => {
        let mut app = self.app.lock().await;
        app.audio_analysis = Some(result);
      }
      Err(e) => {
        self.handle_error(anyhow!(e)).await;
      }
    }
  }

  async fn get_current_user_playlists(&mut self) {
    let limit = self.large_search_limit.to_string();
    let params = vec![("limit", limit.as_str())].into_iter().collect();
    let playlists = self
      .spotify
      .api_get("me/playlists", &params)
      .await
      .and_then(|response| parse_playlists(serde_json::from_str(&response)?));

    match playlists {
      Ok(p) => {
        let mut app = self.app.lock().await;
        app.playlists = Some(p);
        // Select the first playlist
        app.selected_playlist_index = Some(0);
      }
      Err(e) => {
        self.handle_error(anyhow!(e)).await;
      }
    };
  }

  async fn get_recently_played(&mut self) {
    match self
      .spotify
      .current_user_recently_played(Some(self.large_search_limit), None)
      .await
    {
      Ok(result) => {
        let track_ids = result
          .items
          .iter()
          .filter_map(|item| item.track.id.clone())
          .collect::<Vec<TrackId<'static>>>();

        self.current_user_saved_tracks_contains(track_ids).await;

        let mut app = self.app.lock().await;

        app.recently_played.result = Some(result.clone());
      }
      Err(e) => {
        self.handle_error(anyhow!(e)).await;
      }
    }
  }

  async fn get_album(&mut self, album_id: AlbumId<'static>) {
    match self.spotify.album(album_id, None).await {
      Ok(album) => {
        let selected_album = SelectedFullAlbum {
          album,
          selected_index: 0,
        };

        let mut app = self.app.lock().await;

        app.selected_album_full = Some(selected_album);
        app.album_table_context = AlbumTableContext::Full;
        app.push_navigation_stack(RouteId::AlbumTracks, ActiveBlock::AlbumTracks);
      }
      Err(e) => {
        self.handle_error(anyhow!(e)).await;
      }
    }
  }

  async fn get_album_for_track(&mut self, track_id: TrackId<'static>) {
    match self.spotify.track(track_id, None).await {
      Ok(track) => {
        // It is unclear when the id can ever be None, but perhaps a track can be album-less. If
        // so, there isn't much to do here anyways, since we're looking for the parent album.
        let album_id = match track.album.id {
          Some(id) => id,
          None => return,
        };

        if let Ok(album) = self.spotify.album(album_id, None).await {
          // The way we map to the UI is zero-indexed, but Spotify is 1-indexed.
          let zero_indexed_track_number = track.track_number - 1;
          let selected_album = SelectedFullAlbum {
            album,
            // Overflow should be essentially impossible here, so we prefer the cleaner 'as'.
            selected_index: zero_indexed_track_number as usize,
          };

          let mut app = self.app.lock().await;

          app.selected_album_full = Some(selected_album.clone());
          app.saved_album_tracks_index = selected_album.selected_index;
          app.album_table_context = AlbumTableContext::Full;
          app.push_navigation_stack(RouteId::AlbumTracks, ActiveBlock::AlbumTracks);
        }
      }
      Err(e) => {
        self.handle_error(anyhow!(e)).await;
      }
    }
  }

  async fn transfert_playback_to_device(&mut self, device_id: String) {
    match self.spotify.transfer_playback(&device_id, Some(true)).await {
      Ok(()) => {
        self.get_current_playback().await;
      }
      Err(e) => {
        self.handle_error(anyhow!(e)).await;
        return;
      }
    };

    match self.client_config.set_device_id(device_id) {
      Ok(()) => {
        let mut app = self.app.lock().await;
        app.pop_navigation_stack();
      }
      Err(e) => {
        self.handle_error(e).await;
      }
    };
  }

  async fn refresh_authentication(&mut self) {
    match get_token(&self.spotify).await {
      Ok(Some(new_token)) => {
        let mut app = self.app.lock().await;
        app.spotify_token_expiry = get_token_expiry(&new_token);
      }
      Ok(None) => {
        println!("\nFailed to refresh authentication token");
        // TODO panic!
      }
      Err(e) => {
        self.handle_error(anyhow!(e)).await;
      }
    }
  }

  async fn add_item_to_queue(&mut self, item: PlayableId<'static>) {
    match self
      .spotify
      .add_item_to_queue(item, self.client_config.device_id.as_deref())
      .await
    {
      Ok(()) => (),
      Err(e) => {
        self.handle_error(anyhow!(e)).await;
      }
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::{mock_api, user_config::UserConfig};
  use std::sync::mpsc::{channel, Receiver};

  const ID: &str = "4iV5W9uYEdYUVa79Axb7Rh";

  fn track_id(id: &'static str) -> TrackId<'static> {
    TrackId::from_id(id).unwrap()
  }

  fn track() -> serde_json::Value {
    json!({
      "album": {
        "album_type": "album", "artists": [], "external_urls": {}, "href": null, "id": ID,
        "images": [], "name": "album"
      },
      "artists": [], "disc_number": 1, "duration_ms": 200_000, "explicit": false,
      "external_ids": {}, "external_urls": {}, "href": null, "id": ID, "is_local": false,
      "name": "track", "popularity": 1, "preview_url": null, "track_number": 1,
      "type": "track", "uri": format!("spotify:track:{}", ID)
    })
  }

  fn page(items: serde_json::Value) -> serde_json::Value {
    json!({
      "href": "", "items": items, "limit": 4, "next": null, "offset": 0, "previous": null,
      "total": 1
    })
  }

  // Send the events to a local server, and return the requests, the app and the new events
  async fn run(
    events: Vec<IoEvent>,
    request_count: usize,
    respond: impl Fn(&str) -> (&'static str, String) + Send + 'static,
  ) -> (Vec<String>, Arc<Mutex<App>>, Receiver<IoEvent>) {
    let (url, server) = mock_api::serve(request_count, respond);
    let spotify = mock_api::client(&url, Default::default());
    *spotify.get_token().lock().await.unwrap() = Some(Token {
      expires_at: Some(chrono::Utc::now() + TimeDelta::hours(1)),
      ..Default::default()
    });
    let client_config = ClientConfig {
      device_id: Some("device".to_string()),
      ..Default::default()
    };
    let (io_tx, io_rx) = channel();
    let app = Arc::new(Mutex::new(App::new(
      io_tx,
      UserConfig::new(),
      SystemTime::now(),
    )));

    let mut network = Network::new(spotify, client_config, &app);
    for event in events {
      network.handle_network_event(event).await;
    }
    (server.join().unwrap(), app, io_rx)
  }

  fn first_line(request: &str) -> &str {
    request.lines().next().unwrap()
  }

  fn body(request: &str) -> serde_json::Value {
    serde_json::from_str(request.split("\n\n").nth(1).unwrap()).unwrap()
  }

  #[test]
  fn playable_uris_skip_local_files() {
    let ids = [None, Some(track_id("a")), None, Some(track_id("b"))];
    let uris = vec!["spotify:track:a".to_string(), "spotify:track:b".to_string()];
    assert_eq!(get_playable_uris(ids.iter(), 1), (uris.clone(), 0));
    assert_eq!(get_playable_uris(ids.iter(), 3), (uris, 1));
  }

  #[test]
  fn token_expiry_is_10_seconds_early() {
    let token = Token {
      expires_at: chrono::DateTime::from_timestamp(1000, 0),
      ..Default::default()
    };
    assert_eq!(
      get_token_expiry(&token),
      SystemTime::UNIX_EPOCH + Duration::from_secs(990)
    );
  }

  #[tokio::test]
  async fn start_playback_requests() {
    let context = "spotify:user:me:collection".to_string();
    let uris = vec!["spotify:track:a".to_string()];
    let (requests, _app, _io_rx) = run(
      vec![
        IoEvent::StartPlayback(Some(context.clone()), None, Some(3)),
        IoEvent::StartPlayback(None, Some(uris.clone()), Some(0)),
        IoEvent::StartPlayback(None, None, None),
      ],
      3,
      |_| ("204 No Content", String::new()),
    )
    .await;

    for request in &requests {
      assert_eq!(first_line(request), "PUT /me/player/play?device_id=device");
    }
    assert_eq!(
      body(&requests[0]),
      json!({ "context_uri": context, "offset": { "position": 3 } })
    );
    assert_eq!(
      body(&requests[1]),
      json!({ "uris": uris, "offset": { "position": 0 } })
    );
    assert_eq!(body(&requests[2]), json!({}));
  }

  #[tokio::test]
  async fn player_and_library_requests() {
    let playlist_id = PlaylistId::from_id(ID).unwrap();
    let (requests, _app, _io_rx) = run(
      vec![
        IoEvent::AddItemToQueue(track_id(ID).into()),
        IoEvent::ChangeVolume(50),
        IoEvent::Repeat(RepeatState::Off),
        IoEvent::Shuffle(false),
        IoEvent::CurrentUserSavedAlbumAdd(AlbumId::from_id(ID).unwrap()),
        IoEvent::UserFollowPlaylist(playlist_id),
      ],
      7,
      |_| ("200 OK", "".to_string()),
    )
    .await;

    let lines = requests.iter().map(|r| first_line(r)).collect::<Vec<_>>();
    assert_eq!(
      lines,
      vec![
        "POST /me/player/queue?uri=spotify:track:4iV5W9uYEdYUVa79Axb7Rh&device_id=device",
        "PUT /me/player/volume?volume_percent=50&device_id=device",
        "PUT /me/player/repeat?state=context&device_id=device",
        "PUT /me/player/shuffle?state=true&device_id=device",
        "PUT /me/library?uris=spotify%3Aalbum%3A4iV5W9uYEdYUVa79Axb7Rh",
        "PUT /me/library?uris=spotify%3Aplaylist%3A4iV5W9uYEdYUVa79Axb7Rh",
        // Loads the playlists again after following one
        "GET /me/playlists?limit=20",
      ]
    );
  }

  #[tokio::test]
  async fn playlist_tracks_are_loaded() {
    let (requests, app, io_rx) = run(
      vec![IoEvent::GetPlaylistTracks(
        PlaylistId::from_id(ID).unwrap(),
        20,
      )],
      1,
      |_| {
        let mut local_track = track();
        local_track["id"] = json!(null);
        let items = json!([
          { "added_at": "2021-08-24T00:00:00Z", "added_by": null, "is_local": false, "track": track() },
          { "added_at": null, "added_by": null, "is_local": true, "track": local_track },
        ]);
        ("200 OK", page(items).to_string())
      },
    )
    .await;

    let line = first_line(&requests[0]);
    assert!(line.starts_with("GET /playlists/4iV5W9uYEdYUVa79Axb7Rh/items?"));
    assert!(line.contains("limit=20"));
    assert!(line.contains("offset=20"));
    assert_eq!(app.lock().await.track_table.tracks.len(), 2);
    match io_rx.try_recv() {
      Ok(IoEvent::CurrentUserSavedTracksContains(ids)) => assert_eq!(ids, vec![track_id(ID)]),
      event => panic!("unexpected event {:?}", event),
    }
  }

  #[tokio::test]
  async fn current_playback_is_loaded() {
    let (requests, app, _io_rx) = run(vec![IoEvent::GetCurrentPlayback], 1, |_| {
      let context = json!({
        "device": {
          "id": null, "is_active": true, "is_private_session": false, "is_restricted": false,
          "name": "device", "type": "Computer", "volume_percent": null
        },
        "repeat_state": "off", "shuffle_state": false, "context": null,
        "timestamp": 1_629_800_000_000_u64, "progress_ms": 1000, "is_playing": true,
        "item": track(), "currently_playing_type": "track", "actions": { "disallows": {} }
      });
      ("200 OK", context.to_string())
    })
    .await;

    assert_eq!(
      first_line(&requests[0]),
      "GET /me/player?additional_types=episode%2Ctrack"
    );
    let app = app.lock().await;
    assert_eq!(app.api_error, "");
    assert!(matches!(
      app.current_playback_context.as_ref().unwrap().item,
      Some(PlayableItem::Track(_))
    ));
  }

  #[tokio::test]
  async fn search_checks_followed_artists() {
    let (requests, app, io_rx) = run(
      vec![IoEvent::GetSearchResults(
        "a b".to_string(),
        Some(Country::Italy),
      )],
      5,
      |request| {
        let (name, items) = if request.contains("type=artist") {
          let artist = json!({
            "external_urls": {}, "followers": { "href": null, "total": 1 }, "genres": [],
            "href": "", "id": "artist", "images": [], "name": "artist", "popularity": 1
          });
          ("artists", json!([artist]))
        } else if request.contains("type=album") {
          ("albums", json!([track()["album"]]))
        } else if request.contains("type=playlist") {
          ("playlists", json!([]))
        } else if request.contains("type=show") {
          ("shows", json!([]))
        } else {
          ("tracks", json!([track()]))
        };
        ("200 OK", json!({ name: page(items) }).to_string())
      },
    )
    .await;

    for request in &requests {
      let line = first_line(request);
      assert!(line.starts_with("GET /search?"));
      assert!(line.contains("q=a+b"));
      assert!(line.contains("market=IT"));
      assert!(line.contains("limit=4"));
    }
    assert_eq!(app.lock().await.api_error, "");
    match io_rx.try_recv() {
      Ok(IoEvent::UserArtistFollowCheck(ids)) => {
        assert_eq!(ids, vec![ArtistId::from_id("artist").unwrap()])
      }
      event => panic!("unexpected event {:?}", event),
    }
  }

  // Without the fields that Spotify removed in February 2026
  fn new_track() -> Value {
    let mut track = track();
    track.as_object_mut().unwrap().remove("popularity");
    track
  }

  fn new_artist() -> Value {
    json!({ "external_urls": {}, "href": "", "id": "artist", "images": [], "name": "artist" })
  }

  fn playlist(total_field: Option<&str>) -> Value {
    let mut playlist = json!({
      "collaborative": false, "external_urls": {}, "href": "", "id": ID, "images": null,
      "name": "playlist", "public": null, "snapshot_id": "",
      "owner": { "display_name": null, "external_urls": {}, "href": "", "id": "spotify" }
    });
    if let Some(field) = total_field {
      playlist[field] = json!({ "href": "", "total": 7 });
    }
    playlist
  }

  #[tokio::test]
  async fn playlist_items_with_new_fields_are_loaded() {
    let (_, app, _io_rx) = run(
      vec![IoEvent::GetPlaylistTracks(
        PlaylistId::from_id(ID).unwrap(),
        0,
      )],
      1,
      |_| {
        let items = json!([
          { "added_at": null, "added_by": null, "is_local": false, "item": new_track() },
          { "added_at": null, "added_by": null, "is_local": false, "item": null },
        ]);
        ("200 OK", page(items).to_string())
      },
    )
    .await;
    assert_eq!(app.lock().await.track_table.tracks.len(), 1);
  }

  #[tokio::test]
  async fn playlists_without_a_total_are_loaded() {
    let (_, app, io_rx) = run(vec![IoEvent::GetPlaylists], 1, |_| {
      let playlists = json!([
        playlist(Some("items")),
        playlist(Some("tracks")),
        playlist(None),
        null
      ]);
      ("200 OK", page(playlists).to_string())
    })
    .await;

    let mut app = app.lock().await;
    assert_eq!(app.api_error, "");
    let totals = app.playlists.as_ref().unwrap().items.iter();
    assert_eq!(
      totals
        .map(|playlist| playlist.items.total)
        .collect::<Vec<_>>(),
      vec![7, 7, 0]
    );

    // Playing a random track must not panic when the total is unknown
    app.selected_playlist_index = Some(2);
    app.track_table.context = Some(TrackTableContext::MyPlaylists);
    app.push_navigation_stack(RouteId::TrackTable, ActiveBlock::TrackTable);
    crate::handlers::handle_app(crate::event::Key::Char('S'), &mut app);
    match io_rx.try_iter().last() {
      Some(IoEvent::StartPlayback(_, None, offset)) => assert_eq!(offset, Some(0)),
      event => panic!("unexpected event {:?}", event),
    }
  }

  #[tokio::test]
  async fn made_for_you_playlists_are_loaded() {
    let (requests, app, _io_rx) = run(
      vec![IoEvent::MadeForYouSearchAndAdd(
        "playlist".to_string(),
        None,
      )],
      1,
      |_| {
        let playlists = page(json!([playlist(None)]));
        ("200 OK", json!({ "playlists": playlists }).to_string())
      },
    )
    .await;

    assert!(first_line(&requests[0]).contains("limit=10"));
    let app = app.lock().await;
    let playlists = app.library.made_for_you_playlists.get_results(None);
    assert_eq!(playlists.unwrap().items.len(), 1);
  }

  #[tokio::test]
  async fn search_limit_is_at_most_10() {
    let (requests, _app, _io_rx) = run(
      vec![
        IoEvent::UpdateSearchLimits(50, 50),
        IoEvent::GetSearchResults("a".to_string(), None),
      ],
      5,
      |_| ("500 Internal Server Error", String::new()),
    )
    .await;
    for request in &requests {
      assert!(first_line(request).contains("limit=10"));
    }
  }

  #[tokio::test]
  async fn library_is_checked_40_items_at_a_time() {
    let ids = (0..50)
      .map(|i| TrackId::from_id(format!("id{}", i)).unwrap())
      .collect::<Vec<_>>();
    let (requests, app, _io_rx) = run(
      vec![IoEvent::CurrentUserSavedTracksContains(ids.clone())],
      2,
      |request| {
        let count = request.lines().next().unwrap().matches("track").count();
        // Only the items of the second request are saved
        ("200 OK", json!(vec![count == 10; count]).to_string())
      },
    )
    .await;

    assert!(
      first_line(&requests[0]).starts_with("GET /me/library/contains?uris=spotify%3Atrack%3Aid0")
    );
    let app = app.lock().await;
    assert_eq!(app.api_error, "");
    assert_eq!(app.liked_song_ids_set.len(), 10);
    assert!(app.liked_song_ids_set.contains(&ids[40]));
  }

  #[tokio::test]
  async fn artist_page_shows_what_did_load() {
    let event = || {
      IoEvent::GetArtist(
        ArtistId::from_id("artist").unwrap(),
        "artist".to_string(),
        None,
      )
    };
    let (_, app, _io_rx) = run(vec![event()], 3, |request| {
      if first_line(request).contains("/albums") {
        ("200 OK", page(json!([track()["album"]])).to_string())
      } else {
        ("403 Forbidden", String::new())
      }
    })
    .await;
    let app = app.lock().await;
    let artist = app.artist.as_ref().unwrap();
    assert_eq!(artist.albums.items.len(), 1);
    assert!(artist.top_tracks.is_empty());
    assert!(artist.related_artists.is_empty());

    let (_, app, _io_rx) = run(vec![event()], 3, |request| {
      if first_line(request).contains("/top-tracks") {
        ("200 OK", json!({ "tracks": [new_track()] }).to_string())
      } else if first_line(request).contains("/related-artists") {
        ("200 OK", json!({ "artists": [new_artist()] }).to_string())
      } else {
        ("403 Forbidden", String::new())
      }
    })
    .await;
    let app = app.lock().await;
    let artist = app.artist.as_ref().unwrap();
    assert!(artist.albums.items.is_empty());
    assert_eq!(artist.top_tracks.len(), 1);
    assert_eq!(artist.related_artists.len(), 1);
  }

  #[tokio::test]
  async fn user_without_country_is_loaded() {
    let (_, app, _io_rx) = run(vec![IoEvent::GetUser], 1, |_| {
      let user = json!({
        "display_name": null, "external_urls": {}, "href": "", "id": "me", "images": []
      });
      ("200 OK", user.to_string())
    })
    .await;
    let app = app.lock().await;
    assert!(app.user.is_some());
    assert_eq!(app.get_user_country(), None);
  }

  #[tokio::test]
  async fn unknown_playing_item_is_ignored() {
    let (_, app, _io_rx) = run(vec![IoEvent::GetCurrentPlayback], 1, |_| {
      let context = json!({
        "device": {
          "id": "device", "is_active": true, "is_private_session": false, "is_restricted": false,
          "name": "device", "type": "Computer", "volume_percent": 50
        },
        "repeat_state": "off", "shuffle_state": false, "context": null, "timestamp": 0,
        "progress_ms": 1000, "is_playing": true, "item": { "type": "new" },
        "currently_playing_type": "unknown", "actions": { "disallows": {} }
      });
      ("200 OK", context.to_string())
    })
    .await;
    let app = app.lock().await;
    assert_eq!(app.api_error, "");
    assert_eq!(app.current_playback_context.as_ref().unwrap().item, None);
  }

  #[tokio::test]
  async fn api_errors_show_the_message_from_spotify() {
    let error = r#"{ "error": { "status": 404, "message": "No active device found", "reason": "NO_ACTIVE_DEVICE" } }"#;
    let (_, app, _) = run(vec![IoEvent::NextTrack], 1, move |_| {
      ("404 Not Found", error.to_string())
    })
    .await;
    assert_eq!(
      app.lock().await.api_error,
      "Spotify API error code 404: No active device found"
    );

    let (_, app, _) = run(vec![IoEvent::NextTrack], 1, |_| {
      ("429 Too Many Requests\r\nRetry-After: 7", String::new())
    })
    .await;
    assert_eq!(
      app.lock().await.api_error,
      "Exceeded API request limit - please wait 7 seconds"
    );
  }
}
