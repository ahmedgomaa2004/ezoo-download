//! Parsing of HLS playlists (.m3u8).

use anyhow::{anyhow, bail};
use std::collections::HashMap;

#[derive(Debug, Clone, PartialEq)]
pub struct Key {
    pub uri: String,
    pub iv: Option<[u8; 16]>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct InitMap {
    pub url: String,
    /// Optional byte range of the initialization resource: (offset, length)
    pub range: Option<(u64, u64)>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Part {
    pub url: String,
    pub sequence: u64,
    pub key: Option<Key>,
    pub map: Option<InitMap>,
    /// only these bytes of the address (#EXT-X-BYTERANGE): (offset, length)
    pub range: Option<(u64, u64)>,
    /// how long it plays, in seconds (#EXTINF)
    pub duration: f64,
}

#[derive(Debug, Default, PartialEq)]
pub struct MediaPlaylist {
    pub init_url: Option<String>,
    /// only these bytes of the init address: (offset, length)
    pub init_range: Option<(u64, u64)>,
    pub parts: Vec<Part>,
    pub ended: bool,
}

/// Parse `KEY=VALUE,KEY="quoted,value"` attribute lists.
pub fn parse_attrs(s: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let mut key = String::new();
    let mut val = String::new();
    let mut in_key = true;
    let mut quoted = false;
    for c in s.chars() {
        if in_key {
            if c == '=' {
                in_key = false;
            } else if c != ',' {
                key.push(c);
            }
        } else if c == '"' {
            quoted = !quoted;
        } else if c == ',' && !quoted {
            out.insert(key.trim().to_ascii_uppercase(), val.clone());
            key.clear();
            val.clear();
            in_key = true;
        } else {
            val.push(c);
        }
    }
    if !key.trim().is_empty() {
        out.insert(key.trim().to_ascii_uppercase(), val);
    }
    out
}

fn resolve(base: &str, rel: &str) -> anyhow::Result<String> {
    let base = url::Url::parse(base)?;
    Ok(base.join(rel.trim())?.to_string())
}

#[derive(Debug, Clone, PartialEq)]
pub struct AudioRendition {
    pub group_id: String,
    pub name: String,
    pub language: Option<String>,
    pub default: bool,
    pub autoselect: bool,
    pub url: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Variant {
    pub url: String,
    pub bandwidth: u64,
    pub average_bandwidth: Option<u64>,
    pub width: u64,
    pub height: u64,
    pub frame_rate: Option<f64>,
    pub codecs: Option<String>,
    pub audio_group: Option<String>,
    pub audio_url: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct MasterPlaylist {
    pub variants: Vec<Variant>,
    pub audios: Vec<AudioRendition>,
}

/// Parse an HLS master playlist (`#EXT-X-STREAM-INF` variants and
/// `#EXT-X-MEDIA:TYPE=AUDIO` renditions).
pub fn parse_master(base: &str, text: &str) -> anyhow::Result<MasterPlaylist> {
    if text.len() > MAX_PLAYLIST_BYTES {
        bail!("the stream's list is too big");
    }
    let mut audios = Vec::new();
    let mut variants = Vec::new();
    let mut pending: Option<HashMap<String, String>> = None;

    for line in text.lines().map(str::trim) {
        if line.is_empty() {
            continue;
        }
        if let Some(attrs) = line.strip_prefix("#EXT-X-MEDIA:") {
            let a = parse_attrs(attrs);
            if a.get("TYPE").is_some_and(|t| t.eq_ignore_ascii_case("AUDIO")) {
                if let Some(uri) = a.get("URI").map(String::as_str).map(str::trim).filter(|u| !u.is_empty()) {
                    if let Ok(url) = resolve(base, uri) {
                        audios.push(AudioRendition {
                            group_id: a.get("GROUP-ID").cloned().unwrap_or_default(),
                            name: a.get("NAME").cloned().unwrap_or_default(),
                            language: a.get("LANGUAGE").filter(|s| !s.trim().is_empty()).cloned(),
                            default: a.get("DEFAULT").is_some_and(|v| v.eq_ignore_ascii_case("YES")),
                            autoselect: a.get("AUTOSELECT").is_some_and(|v| v.eq_ignore_ascii_case("YES")),
                            url,
                        });
                    }
                }
            }
        } else if line.starts_with("#EXT-X-I-FRAME-STREAM-INF:") {
            pending = None;
        } else if let Some(attrs) = line.strip_prefix("#EXT-X-STREAM-INF:") {
            pending = Some(parse_attrs(attrs));
        } else if !line.starts_with('#') {
            if let Some(a) = pending.take() {
                let (width, height) = a
                    .get("RESOLUTION")
                    .and_then(|r| r.split_once('x').or_else(|| r.split_once('X')))
                    .and_then(|(w, h)| Some((w.trim().parse::<u64>().ok()?, h.trim().parse::<u64>().ok()?)))
                    .unwrap_or((0, 0));
                let bandwidth = a.get("BANDWIDTH").and_then(|b| b.trim().parse().ok()).unwrap_or(0);
                let average_bandwidth = a.get("AVERAGE-BANDWIDTH").and_then(|b| b.trim().parse().ok()).filter(|&b| b > 0);
                let frame_rate = a
                    .get("FRAME-RATE")
                    .and_then(|f| f.trim().parse::<f64>().ok())
                    .filter(|f| f.is_finite() && *f > 0.0 && *f <= 240.0);
                let codecs = a.get("CODECS").map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
                let audio_group = a.get("AUDIO").map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
                variants.push(Variant {
                    url: resolve(base, line)?,
                    bandwidth,
                    average_bandwidth,
                    width,
                    height,
                    frame_rate,
                    codecs,
                    audio_group,
                    audio_url: None,
                });
            }
        }
    }

    // Resolve each variant's audio group against all parsed audio renditions
    // (works regardless of whether #EXT-X-MEDIA precedes or follows STREAM-INF).
    for v in &mut variants {
        if let Some(group) = &v.audio_group {
            let pick = audios
                .iter()
                .filter(|a| a.group_id == *group)
                .max_by_key(|a| (a.default as u8) * 2 + (a.autoselect as u8));
            v.audio_url = pick.map(|a| a.url.clone());
        }
    }

    Ok(MasterPlaylist { variants, audios })
}

/// For a master playlist, return the URL of the highest quality variant.
pub fn best_variant(base: &str, text: &str) -> anyhow::Result<Option<String>> {
    let master = parse_master(base, text)?;
    let mut best: Option<(u64, String)> = None;
    for v in master.variants {
        if best.as_ref().map(|(b, _)| v.bandwidth > *b).unwrap_or(true) {
            best = Some((v.bandwidth, v.url));
        }
    }
    Ok(best.map(|(_, u)| u))
}

/// "1000@200" -> (1000, Some(200)); "1000" -> (1000, None)
/// Rejects empty values, signs, non-digits, zero lengths, and u64 overflow.
fn parse_byterange(s: &str) -> Option<(u64, Option<u64>)> {
    let s = s.trim().trim_matches('"').trim();
    let digits = |v: &str| -> Option<u64> {
        let v = v.trim();
        (!v.is_empty() && v.bytes().all(|b| b.is_ascii_digit())).then(|| v.parse().ok())?
    };
    let (len, off) = match s.split_once('@') {
        Some((len, off)) => (digits(len)?, Some(digits(off)?)),
        None => (digits(s)?, None),
    };
    if len == 0 || off.unwrap_or(0).checked_add(len).is_none() {
        return None;
    }
    Some((len, off))
}

fn parse_iv(s: &str) -> Option<[u8; 16]> {
    let hex = s.trim().trim_start_matches("0x").trim_start_matches("0X");
    if hex.len() != 32 || !hex.is_ascii() {
        return None;
    }
    let mut out = [0u8; 16];
    for i in 0..16 {
        out[i] = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

/// A real stream has a few thousand parts; a list far beyond this is an
/// attack on memory and disk, not a video.
pub const MAX_PARTS: usize = 200_000;
pub const MAX_PLAYLIST_BYTES: usize = 32 << 20;

impl MediaPlaylist {
    /// How long the whole stream plays (seconds).
    pub fn duration(&self) -> f64 {
        self.parts.iter().map(|p| p.duration).sum()
    }

    /// The parts that play between `start` and `end` (seconds): their
    /// numbers, and when the first of them starts.
    pub fn parts_between(&self, start: f64, end: f64) -> (Vec<usize>, f64) {
        let mut at = 0.0;
        let mut chosen = Vec::new();
        let mut first_at = None;
        for (i, p) in self.parts.iter().enumerate() {
            let (a, b) = (at, at + p.duration);
            at = b;
            if b > start && a < end {
                first_at.get_or_insert(a);
                chosen.push(i);
            }
        }
        (chosen, first_at.unwrap_or(0.0))
    }
}

pub fn parse_media(base: &str, text: &str) -> anyhow::Result<MediaPlaylist> {
    if text.len() > MAX_PLAYLIST_BYTES {
        bail!("the stream's list is too big");
    }
    let mut pl = MediaPlaylist::default();
    let mut seq: u64 = 0;
    let mut key: Option<Key> = None;
    let mut current_map: Option<InitMap> = None;
    // #EXT-X-BYTERANGE for the next part, and the (url, end_offset) of the
    // immediately preceding sub-ranged segment (for implicit "@offset").
    let mut next_range: Option<(u64, Option<u64>)> = None;
    let mut prev_range: Option<(String, u64)> = None;
    let mut next_duration = 0.0f64;
    for line in text.lines().map(str::trim) {
        if line.is_empty() {
            continue;
        }
        if let Some(v) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
            seq = v.trim().parse().unwrap_or(0);
        } else if let Some(attrs) = line.strip_prefix("#EXT-X-KEY:") {
            let a = parse_attrs(attrs);
            let method = a.get("METHOD").map(|s| s.to_ascii_uppercase()).unwrap_or_default();
            key = match method.as_str() {
                "NONE" | "" => None,
                "AES-128" => {
                    let uri = a
                        .get("URI")
                        .map(String::as_str)
                        .map(str::trim)
                        .filter(|u| !u.is_empty())
                        .ok_or_else(|| anyhow!("AES-128 key without URI"))?;
                    let iv = match a.get("IV") {
                        Some(v) => Some(parse_iv(v).ok_or_else(|| anyhow!("invalid AES-128 IV"))?),
                        None => None,
                    };
                    Some(Key { uri: resolve(base, uri)?, iv })
                }
                other => bail!("this stream is DRM protected ({other}) and cannot be downloaded"),
            };
        } else if let Some(attrs) = line.strip_prefix("#EXT-X-MAP:") {
            let a = parse_attrs(attrs);
            let uri = a
                .get("URI")
                .map(String::as_str)
                .map(str::trim)
                .filter(|u| !u.is_empty())
                .ok_or_else(|| anyhow!("EXT-X-MAP without URI"))?;
            let range = match a.get("BYTERANGE") {
                Some(r) => {
                    let (len, off) =
                        parse_byterange(r).ok_or_else(|| anyhow!("invalid EXT-X-MAP BYTERANGE"))?;
                    let off = off.unwrap_or(0);
                    off.checked_add(len)
                        .ok_or_else(|| anyhow!("EXT-X-MAP BYTERANGE overflow"))?;
                    Some((off, len))
                }
                None => None,
            };
            let map = InitMap { url: resolve(base, uri)?, range };
            if pl.init_url.is_none() {
                pl.init_url = Some(map.url.clone());
                pl.init_range = map.range;
            }
            current_map = Some(map);
        } else if let Some(v) = line.strip_prefix("#EXTINF:") {
            let n = v.split(',').next().unwrap_or("").trim();
            next_duration = n.parse::<f64>().ok().filter(|d| d.is_finite() && *d >= 0.0 && *d < 86_400.0).unwrap_or(0.0);
        } else if let Some(v) = line.strip_prefix("#EXT-X-BYTERANGE:") {
            next_range = Some(parse_byterange(v).ok_or_else(|| anyhow!("the stream's list has a broken byte range"))?);
        } else if line.starts_with("#EXT-X-ENDLIST") {
            pl.ended = true;
        } else if !line.starts_with('#') {
            if pl.parts.len() >= MAX_PARTS {
                bail!("the stream has too many parts");
            }
            let url = resolve(base, line)?;
            let range = match next_range.take() {
                Some((len, off)) => {
                    let start = match off {
                        Some(o) => o,
                        None => match &prev_range {
                            Some((prev_url, prev_end)) if *prev_url == url => *prev_end,
                            _ => bail!("invalid implicit #EXT-X-BYTERANGE without a preceding sub-range of the same resource"),
                        },
                    };
                    let end = start
                        .checked_add(len)
                        .ok_or_else(|| anyhow!("byte range overflow in playlist"))?;
                    prev_range = Some((url.clone(), end));
                    Some((start, len))
                }
                None => {
                    prev_range = None;
                    None
                }
            };
            pl.parts.push(Part {
                url,
                sequence: seq,
                key: key.clone(),
                map: current_map.clone(),
                range,
                duration: std::mem::take(&mut next_duration),
            });
            seq = seq.wrapping_add(1);
        }
    }
    Ok(pl)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_parts_of_a_clip() {
        let t = "#EXTM3U\n#EXTINF:4.0,\na.ts\n#EXTINF:4.0,\nb.ts\n#EXTINF:4.0,\nc.ts\n#EXTINF:4.0,\nd.ts\n#EXT-X-ENDLIST\n";
        let pl = parse_media("https://x.test/v/list.m3u8", t).unwrap();
        assert_eq!(pl.duration(), 16.0);
        assert_eq!(pl.parts_between(5.0, 9.0), (vec![1, 2], 4.0));
        assert_eq!(pl.parts_between(0.0, 4.0), (vec![0], 0.0));
        assert_eq!(pl.parts_between(15.0, 30.0), (vec![3], 12.0));
    }

    #[test]
    fn oversized_lists_are_refused() {
        let mut huge = String::from("#EXTM3U\n");
        for i in 0..=MAX_PARTS {
            huge.push_str(&format!("p{i}.ts\n"));
        }
        assert!(parse_media("https://x.example/a/list.m3u8", &huge).is_err());
        assert!(parse_media("https://x.example/a/list.m3u8", &"#".repeat(MAX_PLAYLIST_BYTES + 1)).is_err());
        assert!(parse_media("https://x.example/a/list.m3u8", "#EXTM3U\np1.ts\n").is_ok());
    }

    #[test]
    fn byte_ranges() {
        let t = "#EXTM3U\n#EXT-X-MAP:URI=\"all.mp4\",BYTERANGE=\"720@0\"\n#EXTINF:6,\n#EXT-X-BYTERANGE:1000@720\nall.mp4\n#EXTINF:6,\n#EXT-X-BYTERANGE:500\nall.mp4\n#EXTINF:6,\nother.ts\n#EXT-X-ENDLIST\n";
        let p = parse_media("https://cdn.x/v/list.m3u8", t).unwrap();
        assert_eq!(p.init_url.as_deref(), Some("https://cdn.x/v/all.mp4"));
        assert_eq!(p.init_range, Some((0, 720)));
        assert_eq!(p.parts[0].range, Some((720, 1000)));
        assert_eq!(p.parts[1].range, Some((1720, 500)));
        assert_eq!(p.parts[2].range, None);
    }

    #[test]
    fn attrs_with_quotes() {
        let a = parse_attrs("METHOD=AES-128,URI=\"https://k/key?a=1,2\",IV=0x00000000000000000000000000000001");
        assert_eq!(a["METHOD"], "AES-128");
        assert_eq!(a["URI"], "https://k/key?a=1,2");
        assert_eq!(parse_iv(&a["IV"]).unwrap()[15], 1);
    }

    #[test]
    fn master_picks_highest_bandwidth() {
        let m = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=640x360\nlow/index.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=5000000,RESOLUTION=1920x1080\nhigh/index.m3u8\n";
        let u = best_variant("https://cdn.x/v/master.m3u8", m).unwrap().unwrap();
        assert_eq!(u, "https://cdn.x/v/high/index.m3u8");
    }

    #[test]
    fn parse_master_handles_variants_audio_groups_and_iframes() {
        let m = concat!(
            "#EXTM3U\n",
            "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"English\",LANGUAGE=\"en\",AUTOSELECT=YES,URI=\"audio/en.m3u8\"\n",
            "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"Arabic\",LANGUAGE=\"ar\",DEFAULT=YES,AUTOSELECT=YES,URI=\"audio/ar.m3u8\"\n",
            "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"muxed\",NAME=\"Muxed\"\n",
            "#EXT-X-I-FRAME-STREAM-INF:BANDWIDTH=120000,URI=\"iframes.m3u8\"\n",
            "#EXT-X-STREAM-INF:BANDWIDTH=5200000,AVERAGE-BANDWIDTH=4800000,RESOLUTION=1920x1080,FRAME-RATE=60.000,CODECS=\"avc1.64002a,mp4a.40.2\",AUDIO=\"aud\"\n",
            "1080p/index.m3u8\n",
            "#EXT-X-STREAM-INF:BANDWIDTH=2400000,RESOLUTION=1280x720,AUDIO=\"muxed\"\n",
            "https://other.cdn/720/index.m3u8\n",
        );
        let master = parse_master("https://cdn.x/v/master.m3u8", m).unwrap();
        assert_eq!(master.audios.len(), 2);
        assert_eq!(master.variants.len(), 2);
        assert_eq!(master.variants[0].url, "https://cdn.x/v/1080p/index.m3u8");
        assert_eq!(master.variants[0].width, 1920);
        assert_eq!(master.variants[0].height, 1080);
        assert_eq!(master.variants[0].bandwidth, 5_200_000);
        assert_eq!(master.variants[0].average_bandwidth, Some(4_800_000));
        assert_eq!(master.variants[0].frame_rate, Some(60.0));
        assert_eq!(master.variants[0].audio_url.as_deref(), Some("https://cdn.x/v/audio/ar.m3u8"));
        assert_eq!(master.variants[1].url, "https://other.cdn/720/index.m3u8");
        assert_eq!(master.variants[1].height, 720);
        assert_eq!(master.variants[1].audio_url, None);
    }

    #[test]
    fn media_playlist() {
        let m = "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:7\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n#EXTINF:4,\na.ts\n#EXTINF:4,\nb.ts\n#EXT-X-ENDLIST\n";
        let p = parse_media("https://cdn.x/v/index.m3u8", m).unwrap();
        assert!(p.ended);
        assert_eq!(p.parts.len(), 2);
        assert_eq!(p.parts[1].url, "https://cdn.x/v/b.ts");
        assert_eq!(p.parts[1].sequence, 8);
        assert_eq!(p.parts[0].key.as_ref().unwrap().uri, "https://cdn.x/v/key.bin");
    }

    #[test]
    fn drm_is_refused() {
        let m = "#EXTM3U\n#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"skd://x\"\na.ts\n#EXT-X-ENDLIST\n";
        assert!(parse_media("https://cdn.x/index.m3u8", m).is_err());
    }

    #[test]
    fn invalid_implicit_byteranges_and_maps_are_rejected() {
        // Implicit offset at playlist start
        let at_start = "#EXTM3U\n#EXT-X-BYTERANGE:100\nall.mp4\n#EXT-X-ENDLIST\n";
        assert!(parse_media("https://cdn.x/v/list.m3u8", at_start).is_err());

        // Implicit offset after a different URI
        let diff_uri = "#EXTM3U\n#EXT-X-BYTERANGE:100@0\na.mp4\n#EXT-X-BYTERANGE:50\nb.mp4\n#EXT-X-ENDLIST\n";
        assert!(parse_media("https://cdn.x/v/list.m3u8", diff_uri).is_err());

        // Implicit offset after a non-byterange segment of the same URI
        let after_full = "#EXTM3U\n#EXT-X-BYTERANGE:100@0\na.mp4\na.mp4\n#EXT-X-BYTERANGE:50\na.mp4\n#EXT-X-ENDLIST\n";
        assert!(parse_media("https://cdn.x/v/list.m3u8", after_full).is_err());

        // Zero-length and overflowing ranges
        assert!(parse_media("https://cdn.x/list.m3u8", "#EXTM3U\n#EXT-X-BYTERANGE:0@0\na.mp4\n").is_err());
        assert!(parse_media("https://cdn.x/list.m3u8", "#EXTM3U\n#EXT-X-BYTERANGE:10@18446744073709551610\na.mp4\n").is_err());

        // Broken EXT-X-MAP declarations
        assert!(parse_media("https://cdn.x/list.m3u8", "#EXTM3U\n#EXT-X-MAP:BYTERANGE=\"10@0\"\na.mp4\n").is_err());
        assert!(parse_media("https://cdn.x/list.m3u8", "#EXTM3U\n#EXT-X-MAP:URI=\"i.mp4\",BYTERANGE=\"bad\"\na.mp4\n").is_err());
        assert!(parse_media("https://cdn.x/list.m3u8", "#EXTM3U\n#EXT-X-MAP:URI=\"i.mp4\",BYTERANGE=\"0@0\"\na.mp4\n").is_err());
    }

    #[test]
    fn multiple_ext_x_map_track_per_segment() {
        let m = concat!(
            "#EXTM3U\n",
            "#EXT-X-MAP:URI=\"init1.mp4\",BYTERANGE=\"100@0\"\n",
            "#EXTINF:4,\nseg1.m4s\n",
            "#EXTINF:4,\nseg2.m4s\n",
            "#EXT-X-MAP:URI=\"../sub/init2.mp4\"\n",
            "#EXTINF:4,\nseg3.m4s\n",
            "#EXT-X-ENDLIST\n",
        );
        let pl = parse_media("https://cdn.x/v/list.m3u8", m).unwrap();
        assert_eq!(pl.init_url.as_deref(), Some("https://cdn.x/v/init1.mp4"));
        assert_eq!(pl.init_range, Some((0, 100)));
        assert_eq!(pl.parts[0].map, Some(InitMap { url: "https://cdn.x/v/init1.mp4".into(), range: Some((0, 100)) }));
        assert_eq!(pl.parts[1].map, pl.parts[0].map);
        assert_eq!(pl.parts[2].map, Some(InitMap { url: "https://cdn.x/sub/init2.mp4".into(), range: None }));
    }
}
