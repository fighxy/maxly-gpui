//! Sticker sets for the picker and sending (`ASSETS_UPDATE` 27 and `ASSETS_GET_BY_IDS` 28).
//!
//! Komet asks for `FAVORITE_STICKER` and `STICKER` sections with `sync: 0`; the account's sets
//! come in `stickerSets`, the recent stickers in `recentsList` (`stickerId`). The first page of
//! the set catalog is enough for the picker here. Sticker images are fetched by id in one batch.

use max_proto::Opcode;
use max_proto::schema::packets::assets::get_by_ids::{common, sticker, sticker_set};
use max_proto::schema::packets::assets::update as assets_update;
use max_proto::schema::types::assets::Section;
use max_transport::Transport;
use serde::{Deserialize, Serialize};

use crate::Result;

/// How many sets the picker keeps.
const MAX_PACKS: usize = 8;
/// How many stickers of each set the picker keeps.
const MAX_PACK_STICKERS: usize = 64;
/// Upper bound on sticker ids requested in one `ASSETS_GET_BY_IDS` batch.
const MAX_BATCH_STICKERS: usize = 1024;

/// One sticker image.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StickerFace {
    /// Server id, sent as `stickerId`.
    pub id: i64,
    /// PNG/WebP image address.
    pub url: String,
    /// Pixel width (0 if unknown).
    pub width: i32,
    /// Pixel height (0 if unknown).
    pub height: i32,
    /// The set it belongs to, when known.
    pub set_id: Option<i64>,
}

/// A sticker set the picker shows as a tab.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StickerPack {
    /// Server id, when the set came from `STICKER_SET`.
    pub id: Option<i64>,
    /// Set name.
    pub name: String,
    /// Set icon address, when the server sent one.
    pub icon_url: Option<String>,
    /// Stickers in the set's order.
    pub stickers: Vec<StickerFace>,
}

/// What the sticker panel shows.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct StickerCatalog {
    /// Sets, favourites first.
    pub packs: Vec<StickerPack>,
    /// Recently used stickers, newest first.
    pub recent: Vec<StickerFace>,
}

/// Load the account's sticker sets and recent stickers.
pub async fn catalog(transport: &Transport) -> Result<StickerCatalog> {
    let mut favorite_ids = Vec::new();
    let mut catalog_ids = Vec::new();
    let mut recent_ids = Vec::new();

    collect(
        transport,
        "FAVORITE_STICKER",
        &mut favorite_ids,
        &mut recent_ids,
    )
    .await;
    collect(transport, "STICKER", &mut catalog_ids, &mut recent_ids).await;

    let mut set_ids = favorite_ids;
    for id in catalog_ids {
        push_id(&mut set_ids, id);
    }
    set_ids.truncate(MAX_PACKS);

    let mut sets = Vec::new();
    if !set_ids.is_empty() {
        let params = common::Parameters {
            type_: "STICKER_SET".to_string(),
            ids: set_ids.clone(),
        };
        if let Ok(response) = transport
            .call::<_, sticker_set::Response>(Opcode::AssetsGetByIds, &params)
            .await
        {
            sets = response.sticker_sets;
        }
    }

    let pack_stickers: Vec<(i64, Vec<i64>)> = sets
        .iter()
        .map(|set| (set.id, set.stickers.clone()))
        .collect();
    let (wanted, set_of) = select_wanted(&pack_stickers, &recent_ids);
    if wanted.is_empty() {
        return Ok(StickerCatalog::default());
    }

    let params = common::Parameters {
        type_: "STICKER".to_string(),
        ids: wanted.clone(),
    };
    let response: sticker::Response = transport.call(Opcode::AssetsGetByIds, &params).await?;
    let mut faces = std::collections::BTreeMap::new();
    for item in response.stickers {
        if item.url.is_empty() {
            continue;
        }
        faces.insert(
            item.id,
            StickerFace {
                id: item.id,
                url: item.url,
                width: item.width,
                height: item.height,
                set_id: item.set_id.or_else(|| set_of.get(&item.id).copied()),
            },
        );
    }

    let packs: Vec<StickerPack> = sets
        .into_iter()
        .take(MAX_PACKS)
        .filter_map(|set| {
            let stickers: Vec<StickerFace> = set
                .stickers
                .iter()
                .filter_map(|id| faces.get(id).cloned())
                .collect();
            if stickers.is_empty() {
                return None;
            }
            Some(StickerPack {
                id: Some(set.id),
                name: set.name,
                icon_url: (!set.icon_url.is_empty()).then_some(set.icon_url),
                stickers,
            })
        })
        .collect();
    let recent: Vec<StickerFace> = recent_ids
        .iter()
        .filter_map(|id| faces.get(id).cloned())
        .collect();
    Ok(StickerCatalog { packs, recent })
}

/// Pick the sticker ids to fetch for the catalog: up to [`MAX_PACK_STICKERS`] from every
/// set (so a full first set never starves later sets) and the recent stickers, capped at
/// [`MAX_BATCH_STICKERS`] for the single batch request. Returns the ids and each id's set.
fn select_wanted(
    packs: &[(i64, Vec<i64>)],
    recent_ids: &[i64],
) -> (Vec<i64>, std::collections::BTreeMap<i64, i64>) {
    let mut wanted: Vec<i64> = Vec::new();
    let mut set_of = std::collections::BTreeMap::new();
    for (set_id, ids) in packs {
        for id in ids.iter().copied().take(MAX_PACK_STICKERS) {
            if wanted.len() >= MAX_BATCH_STICKERS {
                break;
            }
            push_id(&mut wanted, id);
            set_of.insert(id, *set_id);
        }
        if wanted.len() >= MAX_BATCH_STICKERS {
            break;
        }
    }
    for id in recent_ids {
        if wanted.len() >= MAX_BATCH_STICKERS {
            break;
        }
        push_id(&mut wanted, *id);
    }
    (wanted, set_of)
}

/// Read the sets and recent stickers of one asset section.
async fn collect(
    transport: &Transport,
    type_: &str,
    set_ids: &mut Vec<i64>,
    recent_ids: &mut Vec<i64>,
) {
    let mut response = update(transport, type_, Some(0)).await;
    if !response.as_ref().is_ok_and(|r| !empty_sections(r)) {
        response = update(transport, type_, None).await;
    }
    let Ok(response) = response else {
        return;
    };
    for section in response.sections.iter().flatten() {
        take_section(section, set_ids, recent_ids);
    }
}

async fn update(
    transport: &Transport,
    type_: &str,
    sync: Option<i64>,
) -> Result<assets_update::Response> {
    Ok(transport
        .call(
            Opcode::AssetsUpdate,
            &assets_update::Parameters {
                type_: Some(type_.to_string()),
                sync,
                ..assets_update::Parameters::default()
            },
        )
        .await?)
}

fn empty_sections(response: &assets_update::Response) -> bool {
    response
        .sections
        .as_ref()
        .is_none_or(|sections| sections.is_empty())
}

fn take_section(section: &Section, set_ids: &mut Vec<i64>, recent_ids: &mut Vec<i64>) {
    if let Some(ids) = &section.sticker_sets {
        for id in ids {
            push_id(set_ids, *id);
            if set_ids.len() >= MAX_PACKS {
                break;
            }
        }
    }
    if let Some(items) = &section.recents_list {
        for item in items {
            if item
                .type_
                .as_deref()
                .is_some_and(|type_| type_ != "STICKER")
            {
                continue;
            }
            if let Some(id) = item.sticker_id.or(item.id) {
                push_id(recent_ids, id);
            }
        }
    }
}

fn push_id(ids: &mut Vec<i64>, id: i64) {
    if !ids.contains(&id) {
        ids.push(id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use max_proto::schema::types::assets::RecentItem;

    #[test]
    fn a_section_keeps_sticker_sets_and_sticker_recents() {
        let section = Section {
            sticker_sets: Some(vec![10, 11]),
            recents_list: Some(vec![
                RecentItem {
                    type_: Some("STICKER".into()),
                    sticker_id: Some(5),
                    ..RecentItem::default()
                },
                RecentItem {
                    type_: Some("EMOJI".into()),
                    id: Some(6),
                    ..RecentItem::default()
                },
                RecentItem {
                    id: Some(7),
                    ..RecentItem::default()
                },
            ]),
            ..Section::default()
        };
        let (mut sets, mut recent) = (Vec::new(), Vec::new());
        take_section(&section, &mut sets, &mut recent);
        assert_eq!(sets, vec![10, 11]);
        assert_eq!(recent, vec![5, 7]);
    }

    #[test]
    fn full_first_pack_does_not_starve_other_packs() {
        let packs: Vec<(i64, Vec<i64>)> = (1..=8)
            .map(|set| (set, (1..=100).map(|n| set * 1000 + n).collect()))
            .collect();
        let (wanted, set_of) = select_wanted(&packs, &[99_001, 42]);
        // Every one of the 8 sets contributes its 64 stickers, plus recent 99_001 and 42.
        for set in 1..=8i64 {
            let count = wanted
                .iter()
                .filter(|id| set_of.get(id) == Some(&set))
                .count();
            assert_eq!(count, MAX_PACK_STICKERS, "pack {set}");
        }
        assert!(wanted.contains(&99_001) && wanted.contains(&42));
        assert_eq!(wanted.len(), 8 * MAX_PACK_STICKERS + 2);
        assert_eq!(
            set_of.get(&42),
            None,
            "recent sticker not in any pack has no set"
        );
    }
}
