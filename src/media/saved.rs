//! The bundle's optional content and the explicit on-disk allowlist.

use std::borrow::Cow;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use super::{
    Artwork, Lyrics, LyricsWire, Waveform, WaveformState, artwork_format, decode_artwork,
    parse_lyrics_wire, parse_waveform,
};

pub(crate) const MAX_BUNDLE: usize = 1792 * 1024;
const MAX_SAVED_ARTWORK: usize = 1024 * 1024;

#[derive(Default)]
pub(crate) struct SavedExtras {
    pub(crate) waveform: Option<Waveform>,
    // Default extras also represent temporary read errors and retired files.
    pub(crate) waveform_absent: bool,
    pub(crate) lyrics: Option<Lyrics>,
    pub(crate) artwork: Option<Artwork>,
}

/// Separate raw fields preserve field sizes and duplicate-key validation.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExtrasWire<'a> {
    #[serde(borrow)]
    waveform: Option<&'a RawValue>,
    #[serde(borrow)]
    lyrics: Option<&'a RawValue>,
    #[serde(borrow)]
    artwork: Option<&'a RawValue>,
}

impl<'a> ExtrasWire<'a> {
    fn parse(body: &'a [u8]) -> Option<Self> {
        if body.len() > MAX_BUNDLE
            || body.iter().copied().find(|c| !c.is_ascii_whitespace()) != Some(b'{')
        {
            return None;
        }
        serde_json::from_slice(body).ok()
    }

    fn artwork(&self) -> Option<Artwork> {
        let (wire, body) = saved_artwork(self.artwork?)?;
        decode_artwork(&wire.content_type, &body).ok()
    }
}

#[derive(Serialize)]
struct RetainedExtras<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    waveform: Option<&'a RawValue>, // the waveform wire schema rejects unknown fields
    #[serde(skip_serializing_if = "Option::is_none")]
    lyrics: Option<LyricsWire>,
    #[serde(skip_serializing_if = "Option::is_none")]
    artwork: Option<ArtworkWire<'a>>,
}

pub(crate) fn retain_extras(body: &[u8], id: &str) -> Option<Vec<u8>> {
    let wire = ExtrasWire::parse(body)?;
    let retained = RetainedExtras {
        waveform: wire
            .waveform
            .filter(|raw| ready_waveform(raw, id).is_some()),
        lyrics: wire.lyrics.and_then(|raw| saved_lyrics(raw, id)),
        artwork: wire
            .artwork
            .and_then(|raw| saved_artwork(raw).map(|(wire, _)| wire)),
    };
    if retained.waveform.is_none() && retained.lyrics.is_none() && retained.artwork.is_none() {
        return None;
    }
    let body = serde_json::to_vec(&retained).ok()?;
    (body.len() <= MAX_BUNDLE).then_some(body)
}

pub(crate) fn decode_bundled_artwork(body: &[u8]) -> Option<Artwork> {
    ExtrasWire::parse(body)?.artwork()
}

pub(crate) fn decode_extras(body: &[u8], id: &str) -> SavedExtras {
    let Some(wire) = ExtrasWire::parse(body) else {
        return SavedExtras::default();
    };
    SavedExtras {
        waveform: wire.waveform.and_then(|raw| ready_waveform(raw, id)),
        waveform_absent: wire.waveform.is_none(),
        lyrics: wire
            .lyrics
            .and_then(|raw| saved_lyrics(raw, id))
            .map(Lyrics::from),
        artwork: wire.artwork(),
    }
}

fn object(raw: &RawValue) -> Option<&str> {
    let raw = raw.get().trim_start();
    raw.starts_with('{').then_some(raw)
}

fn ready_waveform(raw: &RawValue, id: &str) -> Option<Waveform> {
    parse_waveform(object(raw)?.as_bytes(), id)
        .ok()
        .filter(|v| v.state == WaveformState::Ready)
}

fn saved_lyrics(raw: &RawValue, id: &str) -> Option<LyricsWire> {
    parse_lyrics_wire(object(raw)?.as_bytes(), id)
        .ok()
        .filter(|lyrics| lyrics.offline_transfer_allowed)
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ArtworkWire<'a> {
    #[serde(borrow)]
    content_type: Cow<'a, str>,
    #[serde(borrow)]
    base64: Cow<'a, str>,
}

fn saved_artwork(raw: &RawValue) -> Option<(ArtworkWire<'_>, Vec<u8>)> {
    // The base64 ceiling can represent one or two extra decoded bytes.
    const MAX_ENCODED: usize = MAX_SAVED_ARTWORK.div_ceil(3) * 4;
    let wire: ArtworkWire<'_> = serde_json::from_str(object(raw)?).ok()?;
    if wire.base64.is_empty() || wire.base64.len() > MAX_ENCODED {
        return None;
    }
    let format = artwork_format(&wire.content_type)?;
    // STANDARD requires canonical padding and rejects nonzero trailing bits.
    let body = STANDARD.decode(wire.base64.as_bytes()).ok()?;
    if body.len() > MAX_SAVED_ARTWORK || image::guess_format(&body).ok()? != format {
        return None;
    }
    Some((wire, body))
}

#[cfg(test)]
pub(crate) mod tests {
    use std::io::Cursor;

    use image::{DynamicImage, Rgba, RgbaImage};
    use serde_json::{Value, json};

    use super::*;

    pub(crate) fn content(id: &str) -> Value {
        json!({
            "waveform": {"version":1,"trackId":id,"state":"ready","sourceGeneration":"src_1",
                "productVersion":"wv_1","algorithmVersion":"energy-u8-v1",
                "frames":4,"sampleRate":4,"channels":1,"durationSeconds":1.0,"bins":[20,85,200,25],
                "integratedLoudnessLufs":-19.4},
            "lyrics": {"version":1,"trackId":id,"recordingVersion":"lyrics_rec","sourceGeneration":"lyrics_1",
                "state":"timed","plainText":"First verse\nSecond verse",
                "lines":[{"startMs":100,"text":"First verse"},{"startMs":500,"text":"Second verse"}],
                "provenance":"local_lrc","attribution":{"ownership":"library","name":"Synthetic Lyrics"},
                "offlineTransferAllowed":true},
            "artwork": artwork("image/png", image::ImageFormat::Png)
        })
    }

    fn artwork(mime: &str, format: image::ImageFormat) -> Value {
        let mut bytes = Cursor::new(Vec::new());
        DynamicImage::ImageRgba8(RgbaImage::from_pixel(1, 1, Rgba([40, 100, 255, 255])))
            .write_to(&mut bytes, format)
            .unwrap();
        json!({"contentType": mime, "base64": STANDARD.encode(bytes.into_inner())})
    }

    #[test]
    fn full_content_and_all_artwork_formats_round_trip() {
        for (mime, format) in [
            ("image/png", image::ImageFormat::Png),
            ("image/jpeg", image::ImageFormat::Jpeg),
            ("image/webp", image::ImageFormat::WebP),
        ] {
            let mut value = content("id");
            value["artwork"] = artwork(mime, format);
            let body = retain_extras(&value.to_vec(), "id").unwrap();
            let decoded = decode_extras(&body, "id");
            assert_eq!(
                decoded.waveform.unwrap().integrated_loudness_lufs,
                Some(-19.4)
            );
            assert_eq!(decoded.lyrics.unwrap().lines[1].start_ms, 500);
            let artwork = decoded.artwork.unwrap();
            assert_eq!(decode_bundled_artwork(&body).unwrap().rgba, artwork.rgba);
            assert_eq!(
                (artwork.width, artwork.height, artwork.rgba.len()),
                (1, 1, 4)
            );
        }
        let mut value = content("id");
        value["lyrics"]["lines"] = json!([]);
        value["lyrics"]["state"] = json!("plain");
        let decoded = decode_extras(&retain_extras(&value.to_vec(), "id").unwrap(), "id");
        assert_eq!(
            decoded.lyrics.unwrap().plain_text.as_deref(),
            Some("First verse\nSecond verse")
        );
    }

    #[test]
    fn legacy_waveform_is_not_saved_or_displayed() {
        let mut value = content("id");
        value["waveform"]["algorithmVersion"] = json!("peak-u8-two-pass-v1-half-up");
        let body = value.to_vec();
        let retained = retain_extras(&body, "id").unwrap();
        let extras: Value = serde_json::from_slice(&retained).unwrap();
        assert!(extras.get("waveform").is_none());
        assert!(extras.get("lyrics").is_some() && extras.get("artwork").is_some());
        assert!(decode_extras(&body, "id").waveform.is_none());
    }

    #[test]
    fn omits_denied_or_malformed_fields_independently() {
        let mut value = content("id");
        value["lyrics"]["offlineTransferAllowed"] = json!(false);
        let body = retain_extras(&value.to_vec(), "id").unwrap();
        assert!(!String::from_utf8_lossy(&body).contains("First verse"));
        assert!(decode_extras(&body, "id").lyrics.is_none());
        assert!(decode_extras(&body, "id").artwork.is_some());

        value["lyrics"]["state"] = json!("instrumental");
        value["lyrics"]["lines"] = json!([]);
        value["lyrics"]["plainText"] = json!("");
        assert!(super::super::parse_lyrics(&value["lyrics"].to_vec(), "id").is_ok());
        assert!(decode_extras(&value.to_vec(), "id").lyrics.is_none());
        let body = retain_extras(&value.to_vec(), "id").unwrap();
        assert!(!String::from_utf8_lossy(&body).contains("instrumental"));

        let mut value = content("id");
        value["lyrics"]["recordingPath"] = json!("/not-retained");
        value["lyrics"]["attribution"]["url"] =
            json!("https://example.invalid/path?secret=synthetic");
        let body = retain_extras(&value.to_vec(), "id").unwrap();
        assert!(!String::from_utf8_lossy(&body).contains("/not-retained"));
        assert!(!String::from_utf8_lossy(&body).contains("secret"));
        assert!(decode_extras(&body, "id").lyrics.is_some());

        value["waveform"]["trackId"] = json!("wrong");
        let encoded = value["artwork"]["base64"].as_str().unwrap().to_owned();
        value["artwork"]["base64"] = json!(format!("{encoded}="));
        let decoded = decode_extras(&value.to_vec(), "id");
        assert!(decoded.artwork.is_none());
        assert!(decoded.waveform.is_none());
        assert!(decoded.lyrics.is_some());
        value["artwork"]["base64"] = json!(STANDARD.encode(vec![0; MAX_SAVED_ARTWORK + 1]));
        assert!(decode_bundled_artwork(&value.to_vec()).is_none());
        assert!(decode_extras(&value.to_vec(), "id").artwork.is_none());
        let cover = artwork("image/png", image::ImageFormat::Png);
        value["artwork"] = json!([cover["contentType"], cover["base64"]]);
        assert!(decode_extras(&value.to_vec(), "id").artwork.is_none());
        assert!(retain_extras(&vec![b' '; MAX_BUNDLE + 1], "id").is_none());
        assert!(retain_extras(b"[]", "id").is_none());
        assert!(retain_extras(br#"{"lyrics":null,"lyrics":null}"#, "id").is_none());
    }

    trait JsonBytes {
        fn to_vec(&self) -> Vec<u8>;
    }

    impl JsonBytes for Value {
        fn to_vec(&self) -> Vec<u8> {
            serde_json::to_vec(self).unwrap()
        }
    }
}
