use crate::db::DB;
use anyhow::{anyhow, Result};
use chrono::{DateTime, Utc};
use haversine_rs::{distance, point::Point, units::Unit};
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::{BufRead, BufReader};
use surrealdb::sql::Thing;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BinLocation {
    pub id: Thing,
    pub latitude: f64,
    pub longitude: f64,
    pub address: String,
    pub preset: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct CreateBinLocation {
    latitude: f64,
    longitude: f64,
    address: String,
}

impl BinLocation {
    pub fn distance(&self, latitude: f64, longitude: f64) -> f64 {
        let point_a = Point::new(latitude, longitude);
        let point_b = Point::new(self.latitude, self.longitude);
        distance(point_a, point_b, Unit::Kilometers)
    }
}

pub async fn get_bin_locations(latitude: f64, longitude: f64) -> Result<Vec<(f64, BinLocation)>> {
    let sql = r#"
    SELECT * FROM bin_location
    WHERE $word NOT IN address
      AND preset != $preset;
    "#;

    let mut response = DB
        .query(sql)
        .bind(("word", "Советск"))
        .bind(("preset", "islands#darkOrangeIcon"))
        .await?;
    let bins: Vec<BinLocation> = response.take(0)?;
    let radius = 1.0;
    let mut filtered_bin_locations = Vec::new();
    for bin_location in bins {
        let distance = bin_location.distance(latitude, longitude);

        if distance <= radius {
            filtered_bin_locations.push((distance, bin_location));
        }
    }
    filtered_bin_locations
        .sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    Ok(filtered_bin_locations)
}

#[derive(Debug, Serialize, Deserialize)]
struct ESSOResponse {
    features: Vec<ESSOFeature>,
}

#[derive(Debug, Serialize, Deserialize)]
struct ESSOFeature {
    id: String,
    properties: ESSOProperties,
    geometry: ESSOGeometry,
    options: ESSOOptions,
}

#[derive(Debug, Serialize, Deserialize)]
#[allow(non_snake_case)]
struct ESSOProperties {
    name: String,
    description: String,
    iconContent: String,
    iconCaption: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct ESSOGeometry {
    coordinates: Vec<f64>,
}

#[derive(Debug, Serialize, Deserialize)]
#[allow(non_snake_case)]
struct ESSOOptions {
    zIndex: i64,
    order: i64,
    preset: String,
}

// The site was rebuilt in 2026; the old WordPress URL (/wp-content/themes/appointment/js/data.js) now returns 404.
pub const ESSO_DATA_URL: &str = "https://new.esoo39.ru/js/maps/data.js?v=0.94";

/// A recycling point as published by ESSO, already mapped to our fields.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EssoPoint {
    pub esso_id: String,
    pub latitude: f64,
    pub longitude: f64,
    pub address: String,
    pub preset: String,
}

pub async fn fetch_esso_points() -> Result<Vec<EssoPoint>> {
    let client = reqwest::Client::new();
    let response = client
        .get(ESSO_DATA_URL)
        .send()
        .await?
        .error_for_status()?
        .json::<ESSOResponse>()
        .await?;

    response
        .features
        .into_iter()
        .map(|feature| {
            let [longitude, latitude] = feature.geometry.coordinates[..] else {
                return Err(anyhow!("ESSO feature {} has malformed coordinates", feature.id));
            };
            Ok(EssoPoint {
                esso_id: feature.id,
                latitude,
                longitude,
                address: feature.properties.iconCaption,
                preset: feature.options.preset,
            })
        })
        .collect()
}

pub async fn get_all_bin_locations() -> Result<Vec<BinLocation>> {
    let bins: Vec<BinLocation> = DB.select("bin_location").await?;
    Ok(bins)
}

/// Mirrors the filter in `get_bin_locations`: points users never get shown.
pub fn is_hidden_from_users(address: &str, preset: &str) -> bool {
    address.contains("Советск") || preset == "islands#darkOrangeIcon"
}

fn point_json(point: &EssoPoint) -> serde_json::Value {
    serde_json::json!({
        "latitude": point.latitude,
        "longitude": point.longitude,
        "address": point.address,
        "preset": point.preset
    })
}

/// Applies a sync in one transaction: `updates` are (record id, new data), `removed` are record ids.
pub async fn apply_esso_changes(
    updates: &[(String, EssoPoint)],
    removed: &[String],
    added: &[EssoPoint],
) -> Result<()> {
    let mut sql = String::from("BEGIN TRANSACTION;\n");
    if !updates.is_empty() {
        sql.push_str("FOR $u IN $updates { UPDATE type::thing('bin_location', $u.id) MERGE $u.data; };\n");
    }
    if !removed.is_empty() {
        sql.push_str("FOR $id IN $removed { DELETE type::thing('bin_location', $id); };\n");
    }
    if !added.is_empty() {
        sql.push_str("INSERT INTO bin_location $added;\n");
    }
    sql.push_str("COMMIT TRANSACTION;");

    let updates: Vec<serde_json::Value> = updates
        .iter()
        .map(|(id, point)| serde_json::json!({ "id": id, "data": point_json(point) }))
        .collect();
    let added: Vec<serde_json::Value> = added.iter().map(point_json).collect();

    DB.query(sql)
        .bind(("updates", updates))
        .bind(("removed", removed.to_vec()))
        .bind(("added", added))
        .await?
        .check()?;
    Ok(())
}

pub fn main_point() -> BinLocation {
    BinLocation {
        id: ("bin_location", "main").into(),
        latitude: 54.697340,
        longitude: 20.470642,
        address: "г. Калининград, улица 5-я Причальная, 2а".to_string(),
        preset: "all".to_string(),
    }
}
