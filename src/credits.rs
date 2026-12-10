//! Artist names and destinations shared by catalog, saved, and playback views.

use crate::{
    ArtistCredit,
    pages::{self, MusicMetadata},
};
use slint::{ModelRc, VecModel};
use std::collections::HashSet;

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct CreditView {
    pub id: String,
    pub name: String,
}

pub(crate) fn authored_credits(music: &MusicMetadata, fallback: &str) -> Vec<CreditView> {
    let mut credits: Vec<_> = music
        .credits
        .iter()
        .map(|credit| CreditView {
            id: credit.artist_id().unwrap_or_default().into(),
            name: pages::artist_label(&credit.name),
        })
        .collect();
    if credits.is_empty() {
        // A legacy label may contain punctuation belonging to a single artist.
        let name = pages::legacy_artist_label(fallback);
        if !name.is_empty() {
            credits.push(CreditView {
                id: String::new(),
                name,
            });
        }
    }
    credits
}

pub(crate) fn catalog_credits(music: &MusicMetadata, fallback: &str) -> Vec<CreditView> {
    with_album_artist(
        authored_credits(music, fallback),
        music.album_artist_target(),
    )
}

/// Resolve an owner link only for presentation. Each distinct ID keeps its
/// first authored position. Names alone never route to a search result.
pub(crate) fn with_album_artist(
    mut credits: Vec<CreditView>,
    owner: Option<(&str, &str)>,
) -> Vec<CreditView> {
    if let Some((id, label)) = owner.filter(|(id, _)| !id.is_empty()) {
        let name = pages::artist_label(label);
        if let Some(known) = credits.iter_mut().find(|c| c.id == id) {
            // An authored link supplies the preferred name, even when a plain
            // copy of the owner's name appeared earlier in the list.
            if known.name.is_empty() {
                known.name.clone_from(&name);
            }
        } else if let Some(plain) = credits
            .iter_mut()
            .find(|c| c.id.is_empty() && !name.is_empty() && c.name == name)
        {
            plain.id = id.into();
        } else {
            credits.push(CreditView {
                id: id.into(),
                name: name.clone(),
            });
        }
        credits.retain(|c| !c.id.is_empty() || name.is_empty() || c.name != name);
    }
    if credits.len() > 1 {
        let mut ids = HashSet::new();
        credits.retain(|c| c.id.is_empty() || ids.insert(c.id.clone()));
    }
    credits
}

pub(crate) fn credit_model(credits: Vec<CreditView>) -> ModelRc<ArtistCredit> {
    if credits.is_empty() {
        return ModelRc::default();
    }
    ModelRc::new(VecModel::from(
        credits
            .into_iter()
            .map(|c| ArtistCredit {
                id: c.id.into(),
                name: c.name.into(),
            })
            .collect::<Vec<_>>(),
    ))
}

pub(crate) fn artist_subtitle(credits: &[CreditView]) -> String {
    credits
        .iter()
        .map(|c| c.name.as_str())
        .filter(|name| !name.is_empty())
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::catalog::ArtistCredit;

    fn credit(id: &str, name: &str) -> ArtistCredit {
        ArtistCredit {
            id: id.into(),
            name: name.into(),
        }
    }

    #[test]
    fn plain_owner_uses_its_verified_link_in_place_and_preserves_guests_and_homonyms() {
        let owner = credit("owner", "Astra Blue");
        let authored = [
            credit("guest", "Guest"),
            credit("", "Astra Blue"),
            credit("other", "Astra Blue"),
            credit("", "Name only"),
        ];
        let music = MusicMetadata::track_credits(&authored, Some(&owner));
        let displayed = catalog_credits(&music, "");
        assert_eq!(
            displayed
                .iter()
                .map(|c| (c.id.as_str(), c.name.as_str()))
                .collect::<Vec<_>>(),
            [
                ("guest", "Guest"),
                ("owner", "Astra Blue"),
                ("other", "Astra Blue"),
                ("", "Name only")
            ]
        );
        assert!(music.credits[1].target.is_none());
    }

    #[test]
    fn saved_owner_and_legacy_label_appear_once() {
        let owner = credit("owner", "Astra Blue");
        let music = MusicMetadata::track_credits(&[], Some(&owner));
        for fallback in ["", "Astra Blue"] {
            let displayed = catalog_credits(&music, fallback);
            assert_eq!(displayed.len(), 1);
            assert_eq!(displayed[0].id, "owner");
            assert_eq!(displayed[0].name, "Astra Blue");
        }
        let displayed = catalog_credits(&music, "Guest");
        assert_eq!(artist_subtitle(&displayed), "Guest, Astra Blue");
        assert!(displayed[0].id.is_empty());
    }
}
