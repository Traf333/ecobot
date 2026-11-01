//! Report what would change in `bin_location` if we synced with ESSO right now.
//! Read-only unless `--apply` is passed, which saves a JSON backup of `bin_location` to the current
//! directory and then applies the sync the same way the daily task does (without notifying the admin).
//!
//! Usage: cargo run --bin esso_diff [-- --apply]

use anyhow::Result;
use ecobot::db::{connect_db, get_all_bin_locations, is_hidden_from_users, ESSO_DATA_URL};
use ecobot::sync::{apply_diff, format_report, load_diff, preset_label};

fn describe(address: &str, preset: &str, lat: f64, lon: f64) -> String {
    let hidden = if is_hidden_from_users(address, preset) { " [скрыта от пользователей]" } else { "" };
    format!("{address} — {} ({preset}) @ {lat:.6},{lon:.6}{hidden}", preset_label(preset))
}

#[tokio::main]
async fn main() -> Result<()> {
    dotenv::dotenv().ok();
    let apply = std::env::args().any(|a| a == "--apply");

    connect_db().await?;
    let diff = load_diff().await?;

    println!("Источник: {ESSO_DATA_URL}");
    println!("В базе: {}, у ЕСОО: {}", diff.db_count, diff.esso_count);
    println!(
        "Без изменений: {}, удалено: {}, добавлено: {}, изменено: {}",
        diff.unchanged,
        diff.removed.len(),
        diff.added.len(),
        diff.changed.len()
    );

    println!("\n=== УДАЛЕНЫ у ЕСОО (есть в базе, нет в источнике): {} ===", diff.removed.len());
    for d in &diff.removed {
        println!("- {}  [db:{}]", describe(&d.address, &d.preset, d.latitude, d.longitude), d.id.id.to_raw());
    }

    println!("\n=== НОВЫЕ у ЕСОО (нет в базе): {} ===", diff.added.len());
    for e in &diff.added {
        println!("+ {}  [esso:{}]", describe(&e.address, &e.preset, e.latitude, e.longitude), e.esso_id);
    }

    println!("\n=== ИЗМЕНЕНЫ: {} ===", diff.changed.len());
    for c in &diff.changed {
        println!("~ {}  [db:{} esso:{}]", c.before.address, c.before.id.id.to_raw(), c.after.esso_id);
        for w in c.descriptions() {
            println!("    {w}");
        }
    }

    println!("\n=== Сообщение админу (HTML) ===\n{}", format_report(&diff));

    if apply && !diff.is_empty() {
        let backup = format!("bin_location_backup_{}.json", chrono::Utc::now().format("%Y%m%d_%H%M%S"));
        std::fs::write(&backup, serde_json::to_string_pretty(&get_all_bin_locations().await?)?)?;
        println!("\nБэкап: {backup}");
        apply_diff(&diff).await?;
        println!("\nИзменения применены.");
    }

    Ok(())
}
