use crate::{app::App, event::Key, network::IoEvent};
use rspotify::model::{
  context::CurrentPlaybackContext,
  idtypes::{Id, TrackId},
  PlayableItem,
};

pub fn handler(key: Key, app: &mut App) {
  if let Key::Char('s') = key {
    if let Some(CurrentPlaybackContext {
      item: Some(item), ..
    }) = app.current_playback_context.to_owned()
    {
      match item {
        PlayableItem::Track(track) => {
          if let Some(track_id) = track.id {
            app.dispatch(IoEvent::ToggleSaveTrack(track_id));
          }
        }
        PlayableItem::Episode(episode) => {
          if let Ok(track_id) = TrackId::from_id(episode.id.id().to_string()) {
            app.dispatch(IoEvent::ToggleSaveTrack(track_id));
          }
        }
        PlayableItem::Unknown(_) => {}
      };
    };
  }
}
