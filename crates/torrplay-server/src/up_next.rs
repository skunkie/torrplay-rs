// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! A profile's up next: what it can resume or watch next, derived from its
//! progress, and its dismissals.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::SystemTime;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use torrplay_api as api;
use torrplay_core::engine::Engine;
use torrplay_core::id::{FileId, TorrentId};
use torrplay_core::library::Kind;
use torrplay_core::pagination::{
    CURSOR_PARAMETER, FilterFingerprint, PAGE_SIZE_PARAMETER, Page, PageRequest, UpNextSortKey,
    paginate,
};
use torrplay_core::profiles::{self, Profile, Reason, VideoFiles};
use torrplay_store::{StoreError, StoredDismissal};

use crate::app::{App, TorrentView, store_failed};
use crate::content;
use crate::headers::negotiate;
use crate::problem::Problem;
use crate::profiles as profile_routes;
use crate::query::{Paging, Query, page_error, reject};
use crate::representation::{self, JSON, NO_CACHE, body_etag, json, profile_path};
use crate::torrents::{not_modified, with_etag};

fn not_found() -> Problem {
    Problem::not_found("The profile's up next lists no entry with this ID.")
}

/// Keep one view per torrent, even for a collection with many files in progress.
struct Entries {
    found: Vec<profiles::Entry>,
    views: HashMap<TorrentId, TorrentView>,
    progress: HashMap<TorrentId, BTreeMap<FileId, profiles::Progress>>,
}

async fn entries<E: Engine>(app: &App<E>, profile: &Profile) -> Result<Entries, Problem> {
    let viewing = app.viewing()?;
    let progress = viewing.profile_progress(&profile.id);
    let dismissals = viewing.dismissals(&profile.id);
    let registry = app.registry()?;
    let mut views: HashMap<_, TorrentView> = HashMap::new();
    for torrent in progress.keys() {
        if let Some(record) = registry.get(torrent.as_str()) {
            views.insert(torrent.clone(), app.observe(record).await?);
        }
    }
    let names: HashMap<_, Vec<(_, String)>> = views
        .iter()
        .filter_map(|(torrent, view)| {
            let metadata = view.record.metadata.as_deref()?;
            let videos = metadata
                .files()
                .iter()
                .map(|file| (file.id(), representation::file_name(file)))
                .filter(|(_, name)| content::media_type(name).0.starts_with("video/"))
                .collect();
            Some((torrent, videos))
        })
        .collect();
    let torrents = names.iter().map(|(torrent, videos)| {
        let view = &views[*torrent];
        let kind = representation::reported_kind(
            view.record.configuration.library(),
            view.record.metadata.as_deref(),
        );
        VideoFiles {
            torrent,
            series: kind == Some(Kind::Series),
            videos: videos
                .iter()
                .map(|(file, name)| (*file, name.as_str()))
                .collect(),
        }
    });
    let found = profiles::up_next(torrents, &progress, &dismissals);
    Ok(Entries {
        found,
        views,
        progress,
    })
}

impl Entries {
    fn find(&self, id: &str) -> Result<&profiles::Entry, Problem> {
        self.found
            .iter()
            .find(|entry| entry.id.as_str() == id)
            .ok_or_else(not_found)
    }

    fn render(
        &self,
        profile: &Profile,
        entry: &profiles::Entry,
    ) -> Result<api::UpNextEntry, Problem> {
        let view = &self.views[&entry.torrent];
        let (_, file) = view
            .record
            .metadata
            .as_deref()
            .and_then(|metadata| metadata.file(entry.file.as_str()))
            .ok_or_else(Problem::internal)?;
        let path = format!("{}/up-next", profile_path(&profile.id));
        let saved = self
            .progress
            .get(&entry.torrent)
            .and_then(|files| files.get(&entry.file));
        Ok(api::UpNextEntry {
            id: entry.id.to_string(),
            reason: match entry.reason {
                Reason::Resume => api::UpNextEntryReason::Resume,
                Reason::NextEpisode => api::UpNextEntryReason::NextEpisode,
            },
            last_active_at: entry.last_active_at.into(),
            torrent: representation::torrent(view),
            file: representation::file(&entry.torrent, file),
            progress: saved
                .map(|saved| representation::progress(profile, &entry.torrent, &entry.file, saved)),
            links: api::UpNextEntryLinks {
                self_field: format!("{path}/{}", entry.id),
            },
        })
    }
}

// Apply both limits before retaining any more copies of the embedded torrent.
fn entry_page<T: serde::Serialize>(
    entries: &[profiles::Entry],
    request: &PageRequest<UpNextSortKey>,
    mut budget: Option<representation::JsonBudget>,
    mut render: impl FnMut(&profiles::Entry) -> Result<T, Problem>,
) -> Result<Page<T>, Problem> {
    let key = |entry: &profiles::Entry| UpNextSortKey::of(&entry.id, entry.last_active_at);
    let page = paginate(entries, |entry| key(entry), request);
    let mut items = Vec::with_capacity(page.items.len());
    let mut next_cursor = page.next_cursor;
    for (index, entry) in page.items.iter().enumerate() {
        let item = render(entry)?;
        if let Some(limit) = &mut budget
            && !limit.item(&item, items.is_empty())
        {
            if index == 0 {
                return Err(Problem::internal());
            }
            next_cursor = Some(request.cursor_after(&key(page.items[index - 1])));
            break;
        }
        items.push(item);
    }
    Ok(Page { items, next_cursor })
}

pub(crate) async fn list<E: Engine>(
    State(app): State<Arc<App<E>>>,
    Path(profile): Path<String>,
    mobile: Option<axum::Extension<crate::MobileFileLists>>,
    uri: Uri,
    headers: HeaderMap,
) -> Result<Response, Problem> {
    negotiate(&headers, JSON)?;
    let query = Query::parse(uri.query());
    let parameters = [PAGE_SIZE_PARAMETER, CURSOR_PARAMETER];
    let mut errors = query.unexpected(&parameters, &parameters);
    let paging = Paging::parse(&query, &mut errors);
    reject(errors)?;
    let request = PageRequest::<UpNextSortKey>::new(
        paging.page_size,
        paging.cursor,
        FilterFingerprint::none(),
    )
    .map_err(|error| Problem::malformed(vec![page_error(error)]))?;
    let profile = profile_routes::find(&app, &profile)?;
    let entries = entries(&app, &profile).await?;
    let path = format!("{}/up-next", profile_path(&profile.id));
    // Reserve both page links, including the next cursor, and the envelope.
    let budget = mobile.map(|_| representation::JsonBudget::new(8 * 1024 * 1024 - 4096));
    let page = entry_page(&entries.found, &request, budget, |entry| {
        entries.render(&profile, entry)
    })?;
    let body = api::UpNextPage {
        items: page.items,
        links: api::UpNextPageLinks {
            next: page
                .next_cursor
                .as_deref()
                .map(|cursor| paging.link(&path, &[], Some(cursor))),
            self_field: paging.link(&path, &[], paging.cursor),
        },
    };
    let etag = body_etag("upn", &body)?;
    if let Some(response) = not_modified(&headers, &etag) {
        return Ok(response);
    }
    let mut response = with_etag(json(StatusCode::OK, &body)?, &etag)?;
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, NO_CACHE);
    Ok(response)
}

pub(crate) async fn get<E: Engine>(
    State(app): State<Arc<App<E>>>,
    Path((profile, entry)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Response, Problem> {
    negotiate(&headers, JSON)?;
    let profile = profile_routes::find(&app, &profile)?;
    let entries = entries(&app, &profile).await?;
    let found = entries.render(&profile, entries.find(&entry)?)?;
    let mut response = json(StatusCode::OK, &found)?;
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, NO_CACHE);
    Ok(response)
}

pub(crate) async fn delete<E: Engine>(
    State(app): State<Arc<App<E>>>,
    Path((profile, entry)): Path<(String, String)>,
) -> Result<Response, Problem> {
    let generation = app.restore_generation();
    let profile = profile_routes::find(&app, &profile)?;
    let _mutation = app.mutation(generation)?;
    let _lane = app.write_lane().await;
    let viewing = app.viewing()?;
    // The listed entry with the ID, found as listing finds it.
    let entries = entries(&app, &profile).await?;
    let found = entries.find(&entry)?;
    let dismissal = StoredDismissal {
        profile: profile.id.clone(),
        entry: found.id.clone(),
        torrent: found.torrent.clone(),
        at: SystemTime::now(),
    };
    app.store()
        .set_dismissal(&dismissal)
        .await
        .map_err(|error| match error {
            StoreError::UnknownProfile => profile_routes::not_found(),
            StoreError::UnknownTorrent => not_found(),
            error => store_failed(error),
        })?;
    viewing.set_dismissal(&profile.id, &dismissal.entry, dismissal.at);
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use torrplay_core::pagination::PageSize;

    #[test]
    fn up_next_renders_only_the_requested_prefix_and_resumes_at_the_first_omitted_entry() {
        let torrent = TorrentId::from_random_bytes([1; 16]);
        let entries: Vec<_> = (0..1000)
            .map(|index| {
                let file = FileId::derive(&[format!("{index}.mkv")]);
                profiles::Entry {
                    id: torrplay_core::id::UpNextEntryId::of_file(&torrent, &file),
                    reason: Reason::Resume,
                    torrent: torrent.clone(),
                    file,
                    last_active_at: SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(index),
                }
            })
            .collect();
        let request = |size, cursor| {
            PageRequest::new(
                PageSize::new(size).unwrap(),
                cursor,
                FilterFingerprint::none(),
            )
            .unwrap()
        };
        let mut rendered = 0;
        let page = entry_page(
            &entries,
            &request(200, None),
            Some(representation::JsonBudget::new(4096 + 2)),
            |_| {
                rendered += 1;
                Ok("a".repeat(4096))
            },
        )
        .unwrap();
        assert_eq!(page.items.len(), 1);
        assert_eq!(rendered, 2);
        let next = entry_page(
            &entries,
            &request(1, page.next_cursor.as_deref()),
            None,
            |entry| {
                rendered += 1;
                Ok(entry.id.to_string())
            },
        )
        .unwrap();
        assert_eq!(rendered, 3);
        assert_eq!(next.items, [entries[998].id.to_string()]);
    }
}
