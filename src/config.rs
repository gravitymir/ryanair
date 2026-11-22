//! Настройки: config.json рядом с exe. Нет файла - создаётся с Ирландией <-> Польшей.

use chrono::NaiveTime;
use serde_json::{json, Value};
use std::fs;
use std::path::Path;

/// Сколько проверок в день допустимо всего (по расписанию и кнопкой вместе).
pub const MAX_CHECKS_PER_DAY: u32 = 2;

/// Направление: код страны (2 буквы, "ie") или аэропорта (3 буквы, "DUB").
#[derive(Clone)]
pub struct Direction {
    pub from: String,
    pub to: String,
    pub enabled: bool,
}

#[derive(Clone)]
pub struct Config {
    pub directions: Vec<Direction>,
    pub days_ahead: i64,
    pub currency: String,
    pub check_at: Vec<NaiveTime>,
    pub port: u16,
}

/// "ie" -> страна, "DUB" -> аэропорт; остальное - ошибка.
pub fn normalize_code(code: &str) -> Result<String, String> {
    let c = code.trim();
    if !c.chars().all(|ch| ch.is_ascii_alphabetic()) {
        return Err(format!("код «{c}»: только латинские буквы"));
    }
    match c.len() {
        2 => Ok(c.to_lowercase()),
        3 => Ok(c.to_uppercase()),
        _ => Err(format!("код «{c}»: нужна страна (ie) или аэропорт (DUB)")),
    }
}

pub fn is_country(code: &str) -> bool {
    code.len() == 2
}

impl Default for Config {
    fn default() -> Self {
        let d = |from: &str, to: &str| Direction { from: from.into(), to: to.into(), enabled: true };
        Config {
            directions: vec![d("ie", "pl"), d("pl", "ie")],
            days_ahead: 90,
            currency: "EUR".into(),
            check_at: vec![NaiveTime::from_hms_opt(9, 0, 0).unwrap()],
            port: 7610,
        }
    }
}

impl Config {
    pub fn from_json(v: &Value) -> Result<Config, String> {
        let mut directions = Vec::new();
        for d in v["directions"].as_array().ok_or("нет списка directions")? {
            let from = normalize_code(d["from"].as_str().unwrap_or(""))?;
            let to = normalize_code(d["to"].as_str().unwrap_or(""))?;
            if from == to {
                return Err(format!("{from} -> {to}: откуда и куда совпадают"));
            }
            if directions.iter().any(|x: &Direction| x.from == from && x.to == to) {
                continue; // повтор - молча убираем
            }
            directions.push(Direction { from, to, enabled: d["enabled"].as_bool().unwrap_or(true) });
        }

        let mut check_at = Vec::new();
        for t in v["check_at"].as_array().map(|a| a.as_slice()).unwrap_or(&[]) {
            let s = t.as_str().unwrap_or("").trim();
            if s.is_empty() {
                continue;
            }
            check_at.push(
                NaiveTime::parse_from_str(s, "%H:%M").map_err(|_| format!("время «{s}»: нужно ЧЧ:ММ"))?,
            );
        }
        check_at.sort();
        check_at.dedup();
        if check_at.is_empty() {
            return Err("нужно хотя бы одно время проверки".into());
        }
        if check_at.len() > MAX_CHECKS_PER_DAY as usize {
            return Err(format!("не больше {MAX_CHECKS_PER_DAY} проверок в день"));
        }

        let currency = v["currency"].as_str().unwrap_or("EUR").trim().to_uppercase();
        if currency.len() != 3 || !currency.chars().all(|c| c.is_ascii_alphabetic()) {
            return Err(format!("валюта «{currency}»: нужен код из 3 букв"));
        }

        Ok(Config {
            directions,
            days_ahead: v["days_ahead"].as_i64().unwrap_or(90).clamp(1, 365),
            currency,
            check_at,
            port: v["port"].as_u64().map(|p| p as u16).filter(|p| *p > 0).unwrap_or(7610),
        })
    }

    pub fn to_json(&self) -> Value {
        json!({
            "directions": self.directions.iter()
                .map(|d| json!({"from": d.from, "to": d.to, "enabled": d.enabled}))
                .collect::<Vec<_>>(),
            "days_ahead": self.days_ahead,
            "currency": self.currency,
            "check_at": self.check_at.iter().map(|t| t.format("%H:%M").to_string()).collect::<Vec<_>>(),
            "port": self.port,
        })
    }

    pub fn load_or_create(path: &Path) -> Result<Config, String> {
        match fs::read_to_string(path) {
            Ok(text) => {
                let v: Value =
                    serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
                Config::from_json(&v).map_err(|e| format!("{}: {e}", path.display()))
            }
            Err(_) => {
                let cfg = Config::default();
                cfg.save(path)?;
                println!("создан {}", path.display());
                Ok(cfg)
            }
        }
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        let tmp = path.with_extension("json.tmp");
        fs::write(&tmp, serde_json::to_string_pretty(&self.to_json()).unwrap())
            .and_then(|_| fs::rename(&tmp, path))
            .map_err(|e| format!("{}: {e}", path.display()))
    }
}
