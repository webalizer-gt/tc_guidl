//! Search results: file names, text filter and sorting.

use std::collections::HashMap;

use crate::twitch::Clip;

#[derive(Debug, Clone)]
pub struct Entry {
    pub clip: Clip,
    pub game: String,
    pub filename: String,
    pub checked: bool,
    pub status: String,
    pub progress: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    All,
    Title,
    Game,
    Creator,
}

impl Scope {
    pub fn from_index(i: i32) -> Self {
        match i {
            1 => Self::Title,
            2 => Self::Game,
            3 => Self::Creator,
            _ => Self::All,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sort {
    DateAsc,
    DateDesc,
    Views,
    Duration,
}

impl Sort {
    pub fn from_index(i: i32) -> Self {
        match i {
            1 => Self::DateDesc,
            2 => Self::Views,
            3 => Self::Duration,
            _ => Self::DateAsc,
        }
    }
}

/// Removes characters that are not allowed (or not wanted) in file names.
pub fn sanitize(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_control() && !"<>:\"/\\|?*.'\u{2019}\u{2018}".contains(*c))
        .collect::<String>()
        .trim()
        .to_string()
}

pub fn format_filename(schema: &str, clip: &Clip, game: &str) -> String {
    // UTC date like the Python version, so existing downloads are recognised.
    let date = clip.created_at.format("%Y-%m-%d").to_string();
    let name = schema
        .replace(".mp4", "")
        .replace("{clip_date}", &date)
        .replace("{game_name}", &sanitize(game))
        .replace("{clip_title}", &sanitize(&clip.title))
        .replace("{clip_creator}", &sanitize(&clip.creator_name))
        .replace("{broadcaster_name}", &sanitize(&clip.broadcaster_name));
    // Leave room for the folder path on Windows (MAX_PATH = 260).
    let name: String = sanitize_path_part(&name).chars().take(180).collect();
    let name = name.trim();
    if name.is_empty() { sanitize(&clip.id) } else { name.to_string() }
}

/// Characters from the schema itself can also be invalid in file names.
fn sanitize_path_part(s: &str) -> String {
    s.chars().filter(|c| !c.is_control() && !"<>:\"/\\|?*".contains(*c)).collect()
}

/// Builds the result entries and makes the file names unique, so that two
/// clips with the same title on the same day do not overwrite each other.
pub fn build_entries(clips: Vec<Clip>, games: &HashMap<String, String>, schema: &str) -> Vec<Entry> {
    let mut used: HashMap<String, u32> = HashMap::new();
    clips
        .into_iter()
        .map(|clip| {
            let game = games.get(&clip.game_id).cloned().unwrap_or_else(|| "Unknown".into());
            let base = format_filename(schema, &clip, &game);
            let n = used.entry(base.to_lowercase()).or_insert(0);
            *n += 1;
            let filename = if *n == 1 { format!("{base}.mp4") } else { format!("{base} ({n}).mp4") };
            Entry { clip, game, filename, checked: true, status: String::new(), progress: 0.0 }
        })
        .collect()
}

/// Splits a query into lower case terms; `"quoted text"` is kept together.
fn terms(query: &str) -> Vec<String> {
    let mut out = Vec::new();
    for (i, part) in query.split('"').enumerate() {
        if i % 2 == 1 {
            let t = part.trim().to_lowercase();
            if !t.is_empty() {
                out.push(t);
            }
        } else {
            out.extend(part.split_whitespace().map(str::to_lowercase));
        }
    }
    out
}

/// Returns the indices of all entries matching the filter, in display order.
/// All terms must match (AND); a leading `-` excludes a term.
pub fn visible_indices(entries: &[Entry], query: &str, scope: Scope, sort: Sort) -> Vec<usize> {
    let terms = terms(query);
    let mut indices: Vec<usize> = entries
        .iter()
        .enumerate()
        .filter(|(_, e)| {
            let haystack = match scope {
                Scope::All => format!("{}\n{}\n{}", e.clip.title, e.game, e.clip.creator_name),
                Scope::Title => e.clip.title.clone(),
                Scope::Game => e.game.clone(),
                Scope::Creator => e.clip.creator_name.clone(),
            }
            .to_lowercase();
            terms.iter().all(|t| match t.strip_prefix('-') {
                Some(excluded) if !excluded.is_empty() => !haystack.contains(excluded),
                _ => haystack.contains(t.as_str()),
            })
        })
        .map(|(i, _)| i)
        .collect();

    match sort {
        Sort::DateAsc => indices.sort_by_key(|&i| entries[i].clip.created_at),
        Sort::DateDesc => indices.sort_by_key(|&i| std::cmp::Reverse(entries[i].clip.created_at)),
        Sort::Views => indices.sort_by_key(|&i| std::cmp::Reverse(entries[i].clip.view_count)),
        Sort::Duration => indices.sort_by(|&a, &b| entries[b].clip.duration.total_cmp(&entries[a].clip.duration)),
    }
    indices
}

pub fn format_duration(seconds: f64) -> String {
    let s = seconds.round() as u64;
    format!("{}:{:02}", s / 60, s % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clip(title: &str, game_id: &str) -> Clip {
        Clip {
            id: "Slug-1".into(),
            url: String::new(),
            broadcaster_name: "Streamer".into(),
            creator_name: "Clipper".into(),
            game_id: game_id.into(),
            title: title.into(),
            view_count: 1,
            created_at: "2026-12-19T20:20:17Z".parse().unwrap(),
            thumbnail_url: String::new(),
            duration: 30.0,
        }
    }

    fn games() -> HashMap<String, String> {
        HashMap::from([("1".into(), "Just Chatting".into()), ("2".into(), "Elden Ring".into())])
    }

    #[test]
    fn filename_is_sanitized_and_unique() {
        let entries = build_entries(
            vec![clip("What?! no way.", "1"), clip("What?! no way.", "1")],
            &games(),
            "{clip_title} - {game_name}",
        );
        assert_eq!(entries[0].filename, "What! no way - Just Chatting.mp4");
        assert_eq!(entries[1].filename, "What! no way - Just Chatting (2).mp4");
    }

    #[test]
    fn filter_by_game_phrase() {
        let entries = build_entries(
            vec![clip("chatting about bosses", "2"), clip("hello", "1"), clip("just a clip", "2")],
            &games(),
            "{clip_title}",
        );
        let v = visible_indices(&entries, "\"just chatting\"", Scope::All, Sort::DateAsc);
        assert_eq!(v, vec![1]);
        let v = visible_indices(&entries, "just chatting", Scope::All, Sort::DateAsc);
        assert_eq!(v, vec![1]);
        let v = visible_indices(&entries, "elden -bosses", Scope::All, Sort::DateAsc);
        assert_eq!(v, vec![2]);
        let v = visible_indices(&entries, "chatting", Scope::Title, Sort::DateAsc);
        assert_eq!(v, vec![0]);
    }
}
