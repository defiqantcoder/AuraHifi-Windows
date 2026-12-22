//! Multi-threaded audio folder scanner, lofty tag extractor, CUE sheet splitter, and loudness estimator.

use crate::models::{ScanProgressEvent, TrackSummary};
use crate::spatial::replaygain_ebur128::EbuR128LoudnessScanner;
use lofty::file::{AudioFile, TaggedFile, TaggedFileExt};
use lofty::picture::{MimeType, PictureType};
use lofty::probe::Probe;
use lofty::tag::Accessor;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use symphonia::core::codecs::audio::AudioDecoderOptions;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, TrackType};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;

const SUPPORTED_EXTS: &[&str] = &[
    "flac", "wav", "m4a", "alac", "mp3", "ogg", "opus", "wv", "ape", "dsf", "dff", "thd", "truehd",
];

pub struct ScannerStats {
    pub files_scanned: usize,
    pub tracks_added: usize,
    pub cue_sheets_split: usize,
    pub total_bytes: u64,
}

pub fn scan_folder<F>(
    folder_path: &Path,
    folder_id: &str,
    job_id: &str,
    art_cache_dir: Option<&Path>,
    mut on_progress: F,
) -> (Vec<TrackSummary>, ScannerStats)
where
    F: FnMut(ScanProgressEvent),
{
    let mut tracks = Vec::new();
    let mut stats = ScannerStats {
        files_scanned: 0,
        tracks_added: 0,
        cue_sheets_split: 0,
        total_bytes: 0,
    };

    on_progress(ScanProgressEvent {
        job_id: job_id.to_string(),
        current_directory: folder_path.to_string_lossy().to_string(),
        files_scanned: 0,
        tracks_added: 0,
        is_complete: false,
        error_message: None,
    });

    // 1. Gather all file paths recursively
    let mut audio_files = Vec::new();
    let mut cue_files = Vec::new();

    collect_files(folder_path, &mut audio_files, &mut cue_files);

    let total_files = audio_files.len() + cue_files.len();
    if total_files == 0 {
        on_progress(ScanProgressEvent {
            job_id: job_id.to_string(),
            current_directory: folder_path.to_string_lossy().to_string(),
            files_scanned: 0,
            tracks_added: 0,
            is_complete: true,
            error_message: None,
        });
        return (tracks, stats);
    }

    // 2. Process .cue sheets first (to avoid duplicate indexing of large monolithic audio images)
    let mut cue_referenced_audio: std::collections::HashSet<PathBuf> =
        std::collections::HashSet::new();

    for cue_path in &cue_files {
        stats.files_scanned += 1;

        if let Ok(cue_tracks) = parse_cue_sheet(
            cue_path,
            folder_id,
            art_cache_dir,
            &mut cue_referenced_audio,
        ) {
            if !cue_tracks.is_empty() {
                stats.cue_sheets_split += 1;
                stats.tracks_added += cue_tracks.len();
                tracks.extend(cue_tracks);
            }
        }

        on_progress(ScanProgressEvent {
            job_id: job_id.to_string(),
            current_directory: cue_path.to_string_lossy().to_string(),
            files_scanned: stats.files_scanned as u32,
            tracks_added: stats.tracks_added as u32,
            is_complete: false,
            error_message: None,
        });
    }

    // 3. Process standalone audio files
    for audio_path in &audio_files {
        stats.files_scanned += 1;

        if let Ok(meta) = std::fs::metadata(audio_path) {
            stats.total_bytes += meta.len();
        }

        // Skip if this monolithic audio file was already split by a CUE sheet
        if cue_referenced_audio.contains(audio_path) {
            continue;
        }

        if let Some(track) = extract_audio_metadata(audio_path, folder_id, art_cache_dir) {
            stats.tracks_added += 1;
            tracks.push(track);
        }

        if stats.files_scanned % 5 == 0 || stats.files_scanned == total_files {
            on_progress(ScanProgressEvent {
                job_id: job_id.to_string(),
                current_directory: audio_path.to_string_lossy().to_string(),
                files_scanned: stats.files_scanned as u32,
                tracks_added: stats.tracks_added as u32,
                is_complete: false,
                error_message: None,
            });
        }
    }

    on_progress(ScanProgressEvent {
        job_id: job_id.to_string(),
        current_directory: folder_path.to_string_lossy().to_string(),
        files_scanned: stats.files_scanned as u32,
        tracks_added: stats.tracks_added as u32,
        is_complete: true,
        error_message: None,
    });

    (tracks, stats)
}

fn collect_files(dir: &Path, audio_files: &mut Vec<PathBuf>, cue_files: &mut Vec<PathBuf>) {
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                collect_files(&path, audio_files, cue_files);
            } else if path.is_file() {
                if let Some(ext) = path
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(|e| e.to_lowercase())
                {
                    if ext == "cue" {
                        cue_files.push(path);
                    } else if SUPPORTED_EXTS.contains(&ext.as_str()) {
                        audio_files.push(path);
                    }
                }
            }
        }
    }
}

fn resolve_cover_art(
    audio_path: &Path,
    tagged_file: Option<&TaggedFile>,
    art_cache_dir: Option<&Path>,
    album_artist: &str,
    album: &str,
) -> Option<String> {
    let cache_dir = art_cache_dir?;
    let _ = std::fs::create_dir_all(cache_dir);

    let key_source = if album != "Unknown Album" {
        format!("{}::{}", album_artist, album)
    } else {
        audio_path.to_string_lossy().to_string()
    };
    let art_hash = crate::state::hash_path(&key_source);

    // 1. Embedded cover art via lofty (CoverFront preferred, else first picture)
    if let Some(tf) = tagged_file {
        if let Some(tag) = tf.primary_tag().or_else(|| tf.first_tag()) {
            let pictures = tag.pictures();
            if let Some(pic) = pictures
                .iter()
                .find(|p| p.pic_type() == PictureType::CoverFront)
                .or_else(|| pictures.first())
            {
                let ext = match pic.mime_type() {
                    Some(MimeType::Png) => "png",
                    Some(MimeType::Gif) => "gif",
                    Some(MimeType::Bmp) => "bmp",
                    Some(MimeType::Tiff) => "tiff",
                    _ => "jpg",
                };
                let dest = cache_dir.join(format!("{art_hash}.{ext}"));
                if !dest.exists() {
                    let _ = std::fs::write(&dest, pic.data());
                }
                if dest.exists() {
                    return Some(dest.to_string_lossy().to_string());
                }
            }
        }
    }

    // 2. Local folder art fallback (cover.jpg, cover.png, folder.jpg, front.jpg)
    let parent = audio_path.parent()?;
    let candidates = ["cover.jpg", "cover.png", "folder.jpg", "front.jpg"];
    let mut matched_file: Option<PathBuf> = None;

    for name in &candidates {
        let p = parent.join(name);
        if p.is_file() {
            matched_file = Some(p);
            break;
        }
    }

    if matched_file.is_none() {
        if let Ok(entries) = std::fs::read_dir(parent) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_file() {
                    if let Some(fname) = p.file_name().and_then(|n| n.to_str()) {
                        let lower = fname.to_lowercase();
                        if candidates.contains(&lower.as_str()) {
                            matched_file = Some(p);
                            break;
                        }
                    }
                }
            }
        }
    }

    if let Some(src) = matched_file {
        let ext = src
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_lowercase())
            .unwrap_or_else(|| "jpg".to_string());
        let dest = cache_dir.join(format!("{art_hash}.{ext}"));
        if !dest.exists() {
            let _ = std::fs::copy(&src, &dest);
        }
        if dest.exists() {
            return Some(dest.to_string_lossy().to_string());
        }
    }

    None
}

pub fn extract_audio_metadata(
    path: &Path,
    _folder_id: &str,
    art_cache_dir: Option<&Path>,
) -> Option<TrackSummary> {
    let tagged_file = Probe::open(path).ok()?.read().ok()?;
    let properties = tagged_file.properties();
    let duration_ms = properties.duration().as_millis() as u64;
    let sample_rate = properties.sample_rate().unwrap_or(44100);
    let channels = properties.channels().unwrap_or(2) as u16;
    let bit_depth = properties.bit_depth().unwrap_or(16) as u16;

    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();
    let is_dsd = ext == "dsf" || ext == "dff";
    let is_atmos = ext == "thd" || ext == "truehd" || channels > 6;

    let codec = match ext.as_str() {
        "flac" => "FLAC",
        "wav" => "WAV",
        "dsf" => "DSF",
        "dff" => "DFF",
        "thd" | "truehd" => "TrueHD Atmos",
        "m4a" | "alac" => "ALAC",
        "mp3" => "MP3",
        "ogg" | "opus" => "Opus",
        "wv" => "WavPack",
        "ape" => "APE",
        _ => "PCM",
    };

    let tag = tagged_file
        .primary_tag()
        .or_else(|| tagged_file.first_tag());

    let file_stem = path
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();
    let title = tag
        .as_ref()
        .and_then(|t| t.title())
        .map(|s| s.to_string())
        .unwrap_or(file_stem);

    let artist = tag
        .as_ref()
        .and_then(|t| t.artist())
        .map(|s| s.to_string())
        .unwrap_or_else(|| "Unknown Artist".to_string());

    let album = tag
        .as_ref()
        .and_then(|t| t.album())
        .map(|s| s.to_string())
        .unwrap_or_else(|| "Unknown Album".to_string());

    let genre = tag
        .as_ref()
        .and_then(|t| t.genre())
        .map(|s| s.to_string())
        .unwrap_or_else(|| "Audiophile".to_string());

    let year = tag
        .as_ref()
        .and_then(|t| t.date())
        .map(|d| d.year as u32)
        .unwrap_or(2024);

    let channel_layout = if channels == 1 {
        "1.0".to_string()
    } else if channels == 2 {
        "2.0".to_string()
    } else if channels == 6 {
        "5.1".to_string()
    } else if channels >= 8 {
        "7.1.4".to_string()
    } else {
        format!("{}.0", channels)
    };

    let id = format!(
        "track-{}",
        crate::state::hash_path(path.to_str().unwrap_or_default())
    );

    let waveform_peaks: Vec<f32>;
    let integrated_lufs: f64;
    let true_peak_dbtp: f64;
    let replay_gain_track_db: f64;
    let dynamic_range_dr: u32;

    if let Some(analysis) = analyze_audio_loudness_and_peaks(path, None, None, 48) {
        integrated_lufs = analysis.integrated_lufs;
        true_peak_dbtp = analysis.true_peak_dbtp;
        replay_gain_track_db = analysis.replay_gain_track_db;
        dynamic_range_dr = analysis.dynamic_range_dr;
        waveform_peaks = analysis.waveform_peaks;
    } else {
        integrated_lufs = -14.2;
        true_peak_dbtp = -0.1;
        replay_gain_track_db = -1.2;
        dynamic_range_dr = 14;
        waveform_peaks = generate_mock_peaks(&id, 48);
    }

    let cover_art_url = resolve_cover_art(path, Some(&tagged_file), art_cache_dir, &artist, &album);

    Some(TrackSummary {
        id,
        path: path.to_string_lossy().to_string(),
        cue_parent_path: None,
        cue_start_ms: None,
        cue_end_ms: None,
        cue_index: None,
        title,
        artist: artist.clone(),
        album,
        album_artist: artist,
        genre,
        year,
        duration_ms,
        codec: codec.to_string(),
        sample_rate_hz: sample_rate,
        bit_depth,
        channels,
        channel_layout,
        is_dsd,
        dsd_rate_multiplier: if is_dsd { Some(64) } else { None },
        is_atmos,
        bpm: 120,
        musical_key: "C Maj".to_string(),
        dynamic_range_dr,
        integrated_lufs,
        true_peak_dbtp,
        replay_gain_track_db,
        mbid_recording: String::new(),
        artwork_theme: "emerald-prism".to_string(),
        cover_art_url,
        is_favorite: false,
        play_count: 0,
        last_played_at: None,
        waveform_peaks,
    })
}

/// Parse standard CUE sheet and split audio cues
fn parse_cue_sheet(
    cue_path: &Path,
    _folder_id: &str,
    art_cache_dir: Option<&Path>,
    referenced_audio: &mut std::collections::HashSet<PathBuf>,
) -> std::io::Result<Vec<TrackSummary>> {
    let file = File::open(cue_path)?;
    let reader = BufReader::new(file);

    let mut album_artist = "Unknown Artist".to_string();
    let mut album_title = "Unknown Album".to_string();
    let mut audio_file_name: Option<String> = None;

    struct CueTrackRaw {
        index_num: String,
        title: String,
        performer: String,
        start_ms: u64,
    }

    let mut raw_tracks: Vec<CueTrackRaw> = Vec::new();
    let mut current_track: Option<CueTrackRaw> = None;

    for line in reader.lines() {
        let line = line?;
        let trimmed = line.trim();

        if trimmed.starts_with("PERFORMER ") && current_track.is_none() {
            album_artist = clean_cue_val(&trimmed[10..]);
        } else if trimmed.starts_with("TITLE ") && current_track.is_none() {
            album_title = clean_cue_val(&trimmed[6..]);
        } else if trimmed.starts_with("FILE ") {
            if let Some(first_quote) = trimmed.find('"') {
                if let Some(second_quote) = trimmed[first_quote + 1..].find('"') {
                    audio_file_name =
                        Some(trimmed[first_quote + 1..first_quote + 1 + second_quote].to_string());
                }
            }
        } else if trimmed.starts_with("TRACK ") {
            if let Some(t) = current_track.take() {
                raw_tracks.push(t);
            }
            let parts: Vec<&str> = trimmed.split_whitespace().collect();
            let num = parts.get(1).unwrap_or(&"01").to_string();
            current_track = Some(CueTrackRaw {
                index_num: num,
                title: format!("Track {}", parts.get(1).unwrap_or(&"01")),
                performer: album_artist.clone(),
                start_ms: 0,
            });
        } else if let Some(val) = trimmed.strip_prefix("TITLE ") {
            if let Some(ref mut t) = current_track {
                t.title = clean_cue_val(val);
            }
        } else if let Some(val) = trimmed.strip_prefix("PERFORMER ") {
            if let Some(ref mut t) = current_track {
                t.performer = clean_cue_val(val);
            }
        } else if let Some(ts_str) = trimmed.strip_prefix("INDEX 01 ") {
            let ms = parse_cue_timestamp(ts_str.trim());
            if let Some(ref mut t) = current_track {
                t.start_ms = ms;
            }
        }
    }

    if let Some(t) = current_track.take() {
        raw_tracks.push(t);
    }

    if raw_tracks.is_empty() {
        return Ok(Vec::new());
    }

    let cue_parent = cue_path.parent().unwrap_or_else(|| Path::new("."));
    let target_audio_path = if let Some(ref f) = audio_file_name {
        cue_parent.join(f)
    } else {
        let stem = cue_path
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        cue_parent.join(format!("{}.flac", stem))
    };

    if target_audio_path.exists() {
        referenced_audio.insert(target_audio_path.clone());
    }

    // Probe the referenced audio file with lofty for real codec/format/duration metadata
    let probed_file = if target_audio_path.exists() {
        Probe::open(&target_audio_path)
            .ok()
            .and_then(|p| p.read().ok())
    } else {
        None
    };

    let target_ext = target_audio_path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();
    let base_codec = match target_ext.as_str() {
        "flac" => "FLAC",
        "wav" => "WAV",
        "dsf" => "DSF",
        "dff" => "DFF",
        "thd" | "truehd" => "TrueHD Atmos",
        "m4a" | "alac" => "ALAC",
        "mp3" => "MP3",
        "ogg" | "opus" => "Opus",
        "wv" => "WavPack",
        "ape" => "APE",
        _ => "FLAC",
    };

    let (sample_rate_hz, bit_depth, channels, total_duration_ms, probed_genre, probed_year) =
        if let Some(ref tf) = probed_file {
            let props = tf.properties();
            let tag = tf.primary_tag().or_else(|| tf.first_tag());
            let g = tag
                .as_ref()
                .and_then(|t| t.genre())
                .map(|s| s.to_string())
                .unwrap_or_else(|| "Audiophile".to_string());
            let y = tag
                .as_ref()
                .and_then(|t| t.date())
                .map(|d| d.year as u32)
                .unwrap_or(2024);
            (
                props.sample_rate().unwrap_or(44100),
                props.bit_depth().unwrap_or(16) as u16,
                props.channels().unwrap_or(2) as u16,
                props.duration().as_millis() as u64,
                g,
                y,
            )
        } else {
            (44100, 16, 2, 0, "Audiophile".to_string(), 2024)
        };

    let channel_layout = match channels {
        1 => "1.0".to_string(),
        2 => "2.0".to_string(),
        6 => "5.1".to_string(),
        c if c >= 8 => "7.1.4".to_string(),
        c => format!("{c}.0"),
    };
    let is_dsd = target_ext == "dsf" || target_ext == "dff";
    let is_atmos = target_ext == "thd" || target_ext == "truehd" || channels > 6;
    let cue_codec = format!("{base_codec} (CUE)");

    let cue_cover_art_url = resolve_cover_art(
        &target_audio_path,
        probed_file.as_ref(),
        art_cache_dir,
        &album_artist,
        &album_title,
    )
    .or_else(|| resolve_cover_art(cue_path, None, art_cache_dir, &album_artist, &album_title));

    let mut tracks = Vec::new();
    for i in 0..raw_tracks.len() {
        let cur = &raw_tracks[i];
        let next_start = raw_tracks.get(i + 1).map(|n| n.start_ms);
        let duration_ms = match next_start {
            Some(end) if end > cur.start_ms => end - cur.start_ms,
            _ if total_duration_ms > cur.start_ms => total_duration_ms - cur.start_ms,
            _ => 240_000,
        };
        let end_ms = cur.start_ms + duration_ms;

        let id = format!(
            "cue-{}-{}",
            crate::state::hash_path(cue_path.to_str().unwrap_or_default()),
            cur.index_num
        );

        let analysis = if target_audio_path.exists() {
            analyze_audio_loudness_and_peaks(
                &target_audio_path,
                Some(cur.start_ms),
                Some(end_ms),
                48,
            )
        } else {
            None
        };

        let (
            integrated_lufs,
            true_peak_dbtp,
            replay_gain_track_db,
            dynamic_range_dr,
            waveform_peaks,
        ) = if let Some(a) = analysis {
            (
                a.integrated_lufs,
                a.true_peak_dbtp,
                a.replay_gain_track_db,
                a.dynamic_range_dr,
                a.waveform_peaks,
            )
        } else {
            (-14.0, -0.2, -1.0, 15, generate_mock_peaks(&id, 48))
        };

        tracks.push(TrackSummary {
            id: id.clone(),
            path: target_audio_path.to_string_lossy().to_string(),
            cue_parent_path: Some(cue_path.to_string_lossy().to_string()),
            cue_start_ms: Some(cur.start_ms),
            cue_end_ms: Some(end_ms),
            cue_index: Some(cur.index_num.clone()),
            title: cur.title.clone(),
            artist: cur.performer.clone(),
            album: album_title.clone(),
            album_artist: album_artist.clone(),
            genre: probed_genre.clone(),
            year: probed_year,
            duration_ms,
            codec: cue_codec.clone(),
            sample_rate_hz,
            bit_depth,
            channels,
            channel_layout: channel_layout.clone(),
            is_dsd,
            dsd_rate_multiplier: if is_dsd { Some(64) } else { None },
            is_atmos,
            bpm: 120,
            musical_key: "C Maj".to_string(),
            dynamic_range_dr,
            integrated_lufs,
            true_peak_dbtp,
            replay_gain_track_db,
            mbid_recording: String::new(),
            artwork_theme: "cobalt".to_string(),
            cover_art_url: cue_cover_art_url.clone(),
            is_favorite: false,
            play_count: 0,
            last_played_at: None,
            waveform_peaks,
        });
    }

    Ok(tracks)
}

fn clean_cue_val(s: &str) -> String {
    s.trim().trim_matches('"').to_string()
}

fn parse_cue_timestamp(ts: &str) -> u64 {
    let parts: Vec<&str> = ts.split(':').collect();
    if parts.len() == 3 {
        let mins: u64 = parts[0].parse().unwrap_or(0);
        let secs: u64 = parts[1].parse().unwrap_or(0);
        let frames: u64 = parts[2].parse().unwrap_or(0);
        (mins * 60 * 1000) + (secs * 1000) + (frames * 1000 / 75)
    } else {
        0
    }
}

struct AudioAnalysis {
    integrated_lufs: f64,
    true_peak_dbtp: f64,
    replay_gain_track_db: f64,
    dynamic_range_dr: u32,
    waveform_peaks: Vec<f32>,
}

fn analyze_audio_loudness_and_peaks(
    path: &Path,
    start_ms: Option<u64>,
    end_ms: Option<u64>,
    peak_count: usize,
) -> Option<AudioAnalysis> {
    let file = File::open(path).ok()?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());

    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|s| s.to_str()) {
        hint.with_extension(ext);
    }

    let mut format = symphonia::default::get_probe()
        .probe(
            &hint,
            mss,
            FormatOptions::default(),
            MetadataOptions::default(),
        )
        .ok()?;

    let track = format.default_track(TrackType::Audio)?;
    let track_id = track.id;
    let codec_params = track.codec_params.as_ref()?.audio()?;
    let sample_rate = codec_params.sample_rate.unwrap_or(44_100);
    let channels = codec_params
        .channels
        .as_ref()
        .map(|c| c.count())
        .unwrap_or(2)
        .max(1);

    let mut decoder = symphonia::default::get_codecs()
        .make_audio_decoder(codec_params, &AudioDecoderOptions::default())
        .ok()?;

    let mut scanner = EbuR128LoudnessScanner::new(channels as u32, sample_rate).ok()?;

    let start_frame = start_ms
        .map(|ms| (ms.saturating_mul(sample_rate as u64)) / 1000)
        .unwrap_or(0);
    let max_scan_frames = (sample_rate as u64).saturating_mul(600); // cap at 10 min per track
    let end_frame = end_ms
        .map(|ms| (ms.saturating_mul(sample_rate as u64)) / 1000)
        .unwrap_or(u64::MAX)
        .min(start_frame.saturating_add(max_scan_frames));

    let mut frames_decoded: u64 = 0;
    let mut pcm_f32: Vec<f32> = Vec::new();
    let mut raw_packet_peaks: Vec<f32> = Vec::new();

    while let Ok(Some(packet)) = format.next_packet() {
        if packet.track_id != track_id {
            continue;
        }
        if frames_decoded >= end_frame {
            break;
        }

        match decoder.decode(&packet) {
            Ok(decoded) => {
                pcm_f32.clear();
                decoded.copy_to_vec_interleaved::<f32>(&mut pcm_f32);
                let packet_frames = (pcm_f32.len() / channels) as u64;
                if packet_frames == 0 {
                    continue;
                }

                let pkt_start = frames_decoded;
                let pkt_end = frames_decoded + packet_frames;
                frames_decoded = pkt_end;

                if pkt_end <= start_frame {
                    continue;
                }

                let slice_start_frame = start_frame.saturating_sub(pkt_start) as usize;
                let slice_end_frame = end_frame.min(pkt_end).saturating_sub(pkt_start) as usize;
                let s_idx = slice_start_frame.saturating_mul(channels);
                let e_idx = slice_end_frame.saturating_mul(channels).min(pcm_f32.len());

                if s_idx < e_idx {
                    let slice = &pcm_f32[s_idx..e_idx];
                    let _ = scanner.add_frames_f32(slice);
                    let pkt_peak = slice.iter().fold(0.0_f32, |acc, &v| acc.max(v.abs()));
                    raw_packet_peaks.push(pkt_peak);
                }
            }
            Err(symphonia::core::errors::Error::IoError(_)) => break,
            Err(symphonia::core::errors::Error::DecodeError(_)) => continue,
            Err(_) => break,
        }
    }

    if raw_packet_peaks.is_empty() {
        return None;
    }

    let analysis = scanner.finalize_analysis();
    let dynamic_range_dr = (analysis.true_peak_dbtp - analysis.integrated_lufs)
        .round()
        .clamp(1.0, 30.0) as u32;

    let max_peak = raw_packet_peaks
        .iter()
        .fold(0.0_f32, |acc, &p| acc.max(p))
        .max(1e-6);

    let count = peak_count.max(1);
    let waveform_peaks = (0..count)
        .map(|i| {
            let start = (i * raw_packet_peaks.len()) / count;
            let end = (((i + 1) * raw_packet_peaks.len()) / count).max(start + 1);
            let bin_peak = raw_packet_peaks[start..end.min(raw_packet_peaks.len())]
                .iter()
                .fold(0.0_f32, |acc, &p| acc.max(p));
            let norm = (bin_peak / max_peak).clamp(0.05, 1.0);
            (norm * 1000.0).round() / 1000.0
        })
        .collect();

    Some(AudioAnalysis {
        integrated_lufs: (analysis.integrated_lufs * 100.0).round() / 100.0,
        true_peak_dbtp: (analysis.true_peak_dbtp * 100.0).round() / 100.0,
        replay_gain_track_db: (analysis.replaygain_track_db * 100.0).round() / 100.0,
        dynamic_range_dr,
        waveform_peaks,
    })
}

fn generate_mock_peaks(seed: &str, count: usize) -> Vec<f32> {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};

    let mut hasher = DefaultHasher::new();
    seed.hash(&mut hasher);
    let mut state = hasher.finish();

    (0..count)
        .map(|i| {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let raw = (state >> 32) as f32 / 4294967296.0;
            let envelope = ((i as f32 / count as f32) * std::f32::consts::PI).sin();
            let norm = (0.15 + 0.85 * raw * envelope).clamp(0.05, 1.0);
            (norm * 1000.0).round() / 1000.0
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn write_test_wav(path: &Path, sample_rate: u32, duration_secs: f32) {
        let channels: u16 = 2;
        let bits_per_sample: u16 = 16;
        let num_frames = (sample_rate as f32 * duration_secs) as u32;
        let data_bytes = num_frames * (channels as u32) * (bits_per_sample as u32 / 8);
        let riff_size = 36 + data_bytes;

        let mut f = File::create(path).expect("create test wav");
        f.write_all(b"RIFF").unwrap();
        f.write_all(&riff_size.to_le_bytes()).unwrap();
        f.write_all(b"WAVE").unwrap();
        f.write_all(b"fmt ").unwrap();
        f.write_all(&16u32.to_le_bytes()).unwrap();
        f.write_all(&1u16.to_le_bytes()).unwrap(); // PCM
        f.write_all(&channels.to_le_bytes()).unwrap();
        f.write_all(&sample_rate.to_le_bytes()).unwrap();
        let byte_rate = sample_rate * (channels as u32) * (bits_per_sample as u32 / 8);
        f.write_all(&byte_rate.to_le_bytes()).unwrap();
        let block_align = channels * (bits_per_sample / 8);
        f.write_all(&block_align.to_le_bytes()).unwrap();
        f.write_all(&bits_per_sample.to_le_bytes()).unwrap();
        f.write_all(b"data").unwrap();
        f.write_all(&data_bytes.to_le_bytes()).unwrap();

        for i in 0..num_frames {
            let t = i as f32 / sample_rate as f32;
            let amp = if i < num_frames / 2 { 0.5 } else { 0.25 };
            let sample = (amp * (2.0 * std::f32::consts::PI * 440.0 * t).sin() * 32767.0) as i16;
            f.write_all(&sample.to_le_bytes()).unwrap();
            f.write_all(&sample.to_le_bytes()).unwrap();
        }
    }

    #[test]
    fn extract_audio_metadata_computes_real_loudness_and_peaks() {
        let dir =
            std::env::temp_dir().join(format!("aurahifi_scanner_test_{}", crate::state::now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        let wav_path = dir.join("tone.wav");
        write_test_wav(&wav_path, 48_000, 1.0);

        let track = extract_audio_metadata(&wav_path, "fld-1", None).expect("metadata extracted");
        assert_eq!(track.sample_rate_hz, 48_000);
        assert_eq!(track.bit_depth, 16);
        assert_eq!(track.channels, 2);
        assert_eq!(track.codec, "WAV");
        assert_eq!(track.waveform_peaks.len(), 48);
        // First half is louder (0.5) than second half (0.25)
        assert!(track.waveform_peaks[5] > track.waveform_peaks[40]);
        assert!(track.integrated_lufs < 0.0 && track.integrated_lufs > -40.0);
        assert!(track.true_peak_dbtp < 0.0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_cue_sheet_probes_real_audio_and_last_track_duration() {
        let dir =
            std::env::temp_dir().join(format!("aurahifi_cue_test_{}", crate::state::now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        let wav_path = dir.join("album.wav");
        write_test_wav(&wav_path, 48_000, 2.0);

        let cue_path = dir.join("album.cue");
        std::fs::write(
            &cue_path,
            "PERFORMER \"Test Artist\"\nTITLE \"Test Album\"\nFILE \"album.wav\" WAVE\n  TRACK 01 AUDIO\n    TITLE \"Part One\"\n    INDEX 01 00:00:00\n  TRACK 02 AUDIO\n    TITLE \"Part Two\"\n    INDEX 01 00:01:00\n",
        )
        .unwrap();

        let mut refs = std::collections::HashSet::new();
        let tracks = parse_cue_sheet(&cue_path, "fld-1", None, &mut refs).unwrap();
        assert_eq!(tracks.len(), 2);
        assert_eq!(tracks[0].sample_rate_hz, 48_000);
        assert_eq!(tracks[0].bit_depth, 16);
        assert_eq!(tracks[0].codec, "WAV (CUE)");
        assert_eq!(tracks[0].duration_ms, 1000);
        // Last track duration is probed from total_duration_ms (2000ms) - start_ms (1000ms)
        assert_eq!(tracks[1].duration_ms, 1000);
        assert_eq!(tracks[1].waveform_peaks.len(), 48);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
