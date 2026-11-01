//! Daily synchronisation of recycling points (`bin_location`) with the ESSO map feed.
//!
//! ESSO feature ids are not unique and our records have their own ids, so points are matched
//! by coordinates: first exact (< EXACT_M), then the nearest leftover within MOVED_M.
//! Matched points get ESSO's address/type/coordinates, unmatched ones are deleted or inserted.
//! Every point from the feed is stored as is; Sovetsk and orange points are filtered out
//! at query time (see `get_bin_locations`), so they can be re-enabled without a resync.

use anyhow::{bail, Result};
use chrono::{Duration, FixedOffset, Utc};
use haversine_rs::{distance, point::Point, units::Unit};
use log::{error, info};
use teloxide::{
    payloads::SendMessageSetters,
    prelude::Requester,
    types::{ChatId, ParseMode},
    Bot,
};

use crate::commands::ADMIN_ID;
use crate::db::{
    apply_esso_changes, fetch_esso_points, get_all_bin_locations, is_hidden_from_users,
    BinLocation, EssoPoint, ESSO_DATA_URL,
};

const EXACT_M: f64 = 1.0;
const MOVED_M: f64 = 50.0;
/// Refuse to apply a sync that would delete more than this share of our points:
/// more likely a broken feed than a real change.
const MAX_REMOVED_SHARE: f64 = 0.5;

const SYNC_HOUR: u32 = 11;
/// Kaliningrad, UTC+2 all year round.
const SYNC_TZ_OFFSET_SECS: i32 = 2 * 3600;

pub struct Change {
    pub before: BinLocation,
    pub after: EssoPoint,
    pub distance_m: f64,
}

impl Change {
    pub fn descriptions(&self) -> Vec<String> {
        let mut what = Vec::new();
        if self.distance_m >= EXACT_M {
            what.push(format!("сдвинута на {:.0} м", self.distance_m));
        }
        if self.before.address != self.after.address {
            what.push(format!("адрес: «{}» → «{}»", self.before.address, self.after.address));
        }
        if self.before.preset != self.after.preset {
            what.push(format!(
                "тип: {} → {}",
                preset_label(&self.before.preset),
                preset_label(&self.after.preset)
            ));
        }
        what
    }

    fn is_hidden(&self) -> bool {
        is_hidden_from_users(&self.before.address, &self.before.preset)
            && is_hidden_from_users(&self.after.address, &self.after.preset)
    }
}

pub struct EssoDiff {
    pub db_count: usize,
    pub esso_count: usize,
    pub unchanged: usize,
    pub removed: Vec<BinLocation>,
    pub added: Vec<EssoPoint>,
    pub changed: Vec<Change>,
}

impl EssoDiff {
    pub fn is_empty(&self) -> bool {
        self.removed.is_empty() && self.added.is_empty() && self.changed.is_empty()
    }
}

pub fn preset_label(preset: &str) -> &'static str {
    match preset {
        "islands#darkgreenIcon" => "со стеклом",
        "islands#blueIcon" => "без стекла",
        "islands#darkOrangeIcon" => "оранжевая",
        _ => "неизвестный тип",
    }
}

fn meters(a: (f64, f64), b: (f64, f64)) -> f64 {
    distance(Point::new(a.0, a.1), Point::new(b.0, b.1), Unit::Kilometers) * 1000.0
}

/// Greedy matching by ascending distance, only pairs closer than `max_m`.
fn match_points(
    db: &[BinLocation],
    esso: &[EssoPoint],
    db_used: &mut [bool],
    esso_used: &mut [bool],
    max_m: f64,
) -> Vec<(usize, usize, f64)> {
    let mut candidates = Vec::new();
    for (i, d) in db.iter().enumerate().filter(|(i, _)| !db_used[*i]) {
        for (j, e) in esso.iter().enumerate().filter(|(j, _)| !esso_used[*j]) {
            let m = meters((d.latitude, d.longitude), (e.latitude, e.longitude));
            if m < max_m {
                candidates.push((i, j, m));
            }
        }
    }
    candidates.sort_by(|a, b| a.2.total_cmp(&b.2));
    let mut pairs = Vec::new();
    for (i, j, m) in candidates {
        if !db_used[i] && !esso_used[j] {
            db_used[i] = true;
            esso_used[j] = true;
            pairs.push((i, j, m));
        }
    }
    pairs
}

pub fn compute_diff(db: Vec<BinLocation>, esso: Vec<EssoPoint>) -> EssoDiff {
    let mut db_used = vec![false; db.len()];
    let mut esso_used = vec![false; esso.len()];
    let mut pairs = match_points(&db, &esso, &mut db_used, &mut esso_used, EXACT_M);
    pairs.extend(match_points(&db, &esso, &mut db_used, &mut esso_used, MOVED_M));

    let mut unchanged = 0;
    let mut changed = Vec::new();
    for (i, j, distance_m) in pairs {
        let change = Change {
            before: db[i].clone(),
            after: esso[j].clone(),
            distance_m,
        };
        if change.descriptions().is_empty() {
            unchanged += 1;
        } else {
            changed.push(change);
        }
    }

    EssoDiff {
        db_count: db.len(),
        esso_count: esso.len(),
        unchanged,
        removed: db.iter().zip(&db_used).filter(|(_, used)| !**used).map(|(d, _)| d.clone()).collect(),
        added: esso.iter().zip(&esso_used).filter(|(_, used)| !**used).map(|(e, _)| e.clone()).collect(),
        changed,
    }
}

pub async fn load_diff() -> Result<EssoDiff> {
    let esso = fetch_esso_points().await?;
    if esso.is_empty() {
        bail!("ESSO feed {ESSO_DATA_URL} returned no points");
    }
    let db = get_all_bin_locations().await?;
    Ok(compute_diff(db, esso))
}

pub async fn apply_diff(diff: &EssoDiff) -> Result<()> {
    if diff.db_count > 0 && diff.removed.len() as f64 > diff.db_count as f64 * MAX_REMOVED_SHARE {
        bail!(
            "sync would remove {} of {} points, refusing to apply",
            diff.removed.len(),
            diff.db_count
        );
    }
    let updates: Vec<(String, EssoPoint)> = diff
        .changed
        .iter()
        .map(|c| (c.before.id.id.to_raw(), c.after.clone()))
        .collect();
    let removed: Vec<String> = diff.removed.iter().map(|d| d.id.id.to_raw()).collect();
    apply_esso_changes(&updates, &removed, &diff.added).await
}

fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

fn map_link(address: &str, lat: f64, lon: f64) -> String {
    format!(
        "<a href=\"https://yandex.ru/maps/?pt={lon},{lat}&amp;z=17\">{}</a>",
        escape_html(address)
    )
}

/// Telegram HTML report for the admin. Points users never see (Sovetsk, orange) are only counted.
pub fn format_report(diff: &EssoDiff) -> String {
    let removed: Vec<_> = diff.removed.iter().filter(|d| !is_hidden_from_users(&d.address, &d.preset)).collect();
    let added: Vec<_> = diff.added.iter().filter(|e| !is_hidden_from_users(&e.address, &e.preset)).collect();
    let changed: Vec<_> = diff.changed.iter().filter(|c| !c.is_hidden()).collect();
    let hidden = diff.removed.len() - removed.len() + diff.added.len() - added.len() + diff.changed.len() - changed.len();

    let mut lines = vec![
        "<b>Синхронизация точек ЕСОО</b>".to_string(),
        format!(
            "Было: {}, стало: {}. Удалено: {}, добавлено: {}, изменено: {}.",
            diff.db_count,
            diff.esso_count,
            diff.removed.len(),
            diff.added.len(),
            diff.changed.len()
        ),
    ];
    if !removed.is_empty() {
        lines.push(format!("\n<b>Удалены ({}):</b>", removed.len()));
        for d in removed {
            lines.push(format!("➖ {} — {}", map_link(&d.address, d.latitude, d.longitude), preset_label(&d.preset)));
        }
    }
    if !added.is_empty() {
        lines.push(format!("\n<b>Добавлены ({}):</b>", added.len()));
        for e in added {
            lines.push(format!("➕ {} — {}", map_link(&e.address, e.latitude, e.longitude), preset_label(&e.preset)));
        }
    }
    if !changed.is_empty() {
        lines.push(format!("\n<b>Изменены ({}):</b>", changed.len()));
        for c in changed {
            let a = &c.after;
            lines.push(format!("✏️ {}: {}", map_link(&a.address, a.latitude, a.longitude), escape_html(&c.descriptions().join("; "))));
        }
    }
    if hidden > 0 {
        lines.push(format!("\nЕщё {hidden} изменений в точках, скрытых от пользователей (Советск, оранжевые)."));
    }
    lines.join("\n")
}

/// Telegram rejects messages over 4096 chars; split on line boundaries.
fn split_message(text: &str) -> Vec<String> {
    const LIMIT: usize = 4000;
    let mut parts = vec![String::new()];
    for line in text.lines() {
        let current = parts.last_mut().unwrap();
        if !current.is_empty() && current.chars().count() + line.chars().count() + 1 > LIMIT {
            parts.push(String::new());
        }
        let current = parts.last_mut().unwrap();
        if !current.is_empty() {
            current.push('\n');
        }
        current.push_str(line);
    }
    parts
}

async fn notify_admin(bot: &Bot, text: &str) {
    for part in split_message(text) {
        if let Err(err) = bot
            .send_message(ChatId(ADMIN_ID), part)
            .parse_mode(ParseMode::Html)
            .disable_web_page_preview(true)
            .await
        {
            error!("Failed to notify admin about ESSO sync: {:?}", err);
        }
    }
}

/// Runs one sync. Admin is notified when something changed or the sync failed.
pub async fn sync_and_notify(bot: &Bot) {
    let result = async {
        let diff = load_diff().await?;
        if !diff.is_empty() {
            apply_diff(&diff).await?;
        }
        anyhow::Ok(diff)
    }
    .await;

    match result {
        Ok(diff) if diff.is_empty() => info!("ESSO sync: no changes ({} points)", diff.db_count),
        Ok(diff) => {
            info!(
                "ESSO sync applied: removed {}, added {}, changed {}",
                diff.removed.len(),
                diff.added.len(),
                diff.changed.len()
            );
            notify_admin(bot, &format_report(&diff)).await;
        }
        Err(err) => {
            error!("ESSO sync failed: {:?}", err);
            notify_admin(bot, &format!("⚠️ Синхронизация точек ЕСОО не удалась: {}", escape_html(&format!("{err:#}")))).await;
        }
    }
}

fn until_next_run() -> std::time::Duration {
    let tz = FixedOffset::east_opt(SYNC_TZ_OFFSET_SECS).unwrap();
    let now = Utc::now().with_timezone(&tz);
    let mut next = now
        .date_naive()
        .and_hms_opt(SYNC_HOUR, 0, 0)
        .unwrap()
        .and_local_timezone(tz)
        .unwrap();
    if next <= now {
        next += Duration::days(1);
    }
    (next - now).to_std().unwrap_or_default()
}

/// Spawns a background task that syncs every day at SYNC_HOUR Kaliningrad time.
pub fn spawn_daily_sync(bot: Bot) {
    tokio::spawn(async move {
        loop {
            let wait = until_next_run();
            info!("Next ESSO sync in {} min", wait.as_secs() / 60);
            tokio::time::sleep(wait).await;
            sync_and_notify(&bot).await;
        }
    });
}
