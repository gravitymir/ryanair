//! Запросы к сайту Ryanair (неофициальные эндпоинты, без ключа).
//!   цены      - services-api.ryanair.com/farfnd/v4/oneWayFares, по запросу на направление;
//!   аэропорты - www.ryanair.com/api/views/locate/5/airports/en/active, кеш 7 дней;
//!   маршруты  - .../searchWidget/routes/en/airport/<IATA>, кеш 7 дней на аэропорт.
//! Кеш - в data/; если сайт недоступен, берётся старый кеш.

use crate::config::{is_country, Direction};
use chrono::{Duration, Local};
use serde_json::{json, Value};
use std::fs;
use std::path::Path;

const FARES: &str = "https://services-api.ryanair.com/farfnd/v4/oneWayFares";
const AIRPORTS: &str = "https://www.ryanair.com/api/views/locate/5/airports/en/active";
const ROUTES: &str = "https://www.ryanair.com/api/views/locate/searchWidget/routes/en/airport/";
const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
                  (KHTML, like Gecko) Chrome/140.0 Safari/537.36";
const CACHE_DAYS: u64 = 7;

pub struct Fare {
    pub from: String,
    pub to: String,
    pub from_city: String,
    pub to_city: String,
    pub depart: String, // "2027-01-17T17:35:00"
    pub price: f64,
    pub currency: String,
    pub flight: String,
}

/// GET с заголовками браузера; 404 -> Ok(None) (например, у маршрута нет рейсов в этом месяце).
pub fn get_opt(url: &str) -> Result<Option<Value>, String> {
    let resp = ureq::get(url)
        .set("User-Agent", UA)
        .set("Accept", "application/json")
        .timeout(std::time::Duration::from_secs(30))
        .call();
    match resp {
        Ok(r) => {
            let body = r.into_string().map_err(|e| e.to_string())?;
            serde_json::from_str(&body).map(Some).map_err(|e| format!("ответ не JSON: {e}"))
        }
        Err(ureq::Error::Status(404, _)) => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

/// get_opt для долгих догрузок: обрыв связи или тайм-аут - ещё две попытки, через 30 и 90 с,
/// чтобы один сбой сети не останавливал догрузку на час. Ответ сайта с ошибкой (4xx/5xx) -
/// без повторов, сразу ошибка.
pub fn get_opt_retry(url: &str) -> Result<Option<Value>, String> {
    let mut waits = [30u64, 90].into_iter();
    loop {
        match get_opt(url) {
            Err(e) if is_network_error(&e) => match waits.next() {
                Some(s) => {
                    eprintln!("{e}; повтор через {s} с");
                    std::thread::sleep(std::time::Duration::from_secs(s));
                }
                None => return Err(e),
            },
            r => return r,
        }
    }
}

fn is_network_error(e: &str) -> bool {
    let e = e.to_lowercase();
    ["connection", "timed out", "timeout", "dns", "reset", "broken pipe"].iter().any(|w| e.contains(w))
}

/// Аэропорты только из кеша, без запроса к сайту.
pub fn airports_cached(data: &Path) -> Option<Value> {
    read_json(&data.join("cache").join("airports.json"))
}

/// Есть ли свежий кеш маршрутов аэропорта (тогда routes() не пойдёт на сайт).
pub fn routes_fresh(data: &Path, iata: &str) -> bool {
    fresh(&data.join("cache").join(format!("routes_{}.json", iata.to_uppercase())))
}

fn get(req: ureq::Request) -> Result<Value, String> {
    let resp = req
        .set("User-Agent", UA)
        .set("Accept", "application/json")
        .timeout(std::time::Duration::from_secs(30))
        .call()
        .map_err(|e| e.to_string())?;
    let body = resp.into_string().map_err(|e| e.to_string())?;
    serde_json::from_str(&body).map_err(|e| format!("ответ не JSON: {e}"))
}

/// Один запрос: самые дешёвые рейсы по каждой паре аэропортов направления.
pub fn fares(dir: &Direction, days_ahead: i64, currency: &str) -> Result<Vec<Fare>, String> {
    let today = Local::now().date_naive();
    let date_from = (today + Duration::days(1)).format("%Y-%m-%d").to_string();
    let date_to = (today + Duration::days(days_ahead)).format("%Y-%m-%d").to_string();
    let from_key = if is_country(&dir.from) { "departureCountryCode" } else { "departureAirportIataCode" };
    let to_key = if is_country(&dir.to) { "arrivalCountryCode" } else { "arrivalAirportIataCode" };

    let v = get(
        ureq::get(FARES)
            .query(from_key, &dir.from)
            .query(to_key, &dir.to)
            .query("outboundDepartureDateFrom", &date_from)
            .query("outboundDepartureDateTo", &date_to)
            .query("currency", currency)
            .query("language", "en")
            .query("market", "en-ie")
            .query("limit", "100"),
    )
    .map_err(|e| format!("{} -> {}: {e}", dir.from, dir.to))?;

    let list = v["fares"]
        .as_array()
        .ok_or(format!("{} -> {}: в ответе нет fares", dir.from, dir.to))?;
    Ok(list
        .iter()
        .filter_map(|f| {
            let o = &f["outbound"];
            Some(Fare {
                from: o["departureAirport"]["iataCode"].as_str()?.to_string(),
                to: o["arrivalAirport"]["iataCode"].as_str()?.to_string(),
                from_city: o["departureAirport"]["name"].as_str().unwrap_or("").to_string(),
                to_city: o["arrivalAirport"]["name"].as_str().unwrap_or("").to_string(),
                depart: o["departureDate"].as_str().unwrap_or("").to_string(),
                price: o["price"]["value"].as_f64()?,
                currency: o["price"]["currencyCode"].as_str().unwrap_or("").to_string(),
                flight: o["flightNumber"].as_str().unwrap_or("").to_string(),
            })
        })
        .collect())
}

fn fresh(path: &Path) -> bool {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .map_or(false, |age| age.as_secs() < CACHE_DAYS * 86400)
}

fn read_json(path: &Path) -> Option<Value> {
    serde_json::from_str(&fs::read_to_string(path).ok()?).ok()
}

/// Кеш: свежий файл - из него; иначе запрос; не вышло - старый файл.
fn cached(path: &Path, fetch: impl FnOnce() -> Result<Value, String>) -> Result<Value, String> {
    if fresh(path) {
        if let Some(v) = read_json(path) {
            return Ok(v);
        }
    }
    match fetch() {
        Ok(v) => {
            if let Some(dir) = path.parent() {
                let _ = fs::create_dir_all(dir);
            }
            let _ = fs::write(path, v.to_string());
            Ok(v)
        }
        Err(e) => read_json(path).ok_or(e),
    }
}

/// Аэропорты Ryanair: [{code, name, city, country, country_name}].
pub fn airports(data: &Path) -> Result<Value, String> {
    cached(&data.join("cache").join("airports.json"), || {
        let raw = get(ureq::get(AIRPORTS))?;
        let list: Vec<Value> = raw
            .as_array()
            .ok_or("список аэропортов: не массив")?
            .iter()
            .filter_map(|a| {
                Some(json!({
                    "code": a["code"].as_str()?,
                    "name": a["name"].as_str().unwrap_or(""),
                    "city": a["city"]["name"].as_str().unwrap_or(""),
                    "country": a["country"]["code"].as_str()?,
                    "country_name": a["country"]["name"].as_str().unwrap_or(""),
                }))
            })
            .collect();
        Ok(Value::Array(list))
    })
}

/// Куда летают из аэропорта: ["ACE", "AGP", ...].
pub fn routes(data: &Path, iata: &str) -> Result<Value, String> {
    let iata = iata.to_uppercase();
    if iata.len() != 3 || !iata.chars().all(|c| c.is_ascii_alphabetic()) {
        return Err(format!("аэропорт «{iata}»: нужен код из 3 букв"));
    }
    cached(&data.join("cache").join(format!("routes_{iata}.json")), || {
        let raw = get(ureq::get(&format!("{ROUTES}{iata}")))?;
        let list: Vec<Value> = raw
            .as_array()
            .ok_or("маршруты: не массив")?
            .iter()
            .filter_map(|r| Some(json!(r["arrivalAirport"]["code"].as_str()?)))
            .collect();
        Ok(Value::Array(list))
    })
}
