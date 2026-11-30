//! Translations. English and Czech are built into the exe.
//! Optional extra/override files are READ (never written) from the exe's folder:
//! `VideoClipper.<code>.json`, e.g. `VideoClipper.de.json`.

use std::collections::HashMap;

pub struct Lang {
    pub code: String,
    pub name: String,
    map: HashMap<String, String>,
}

pub struct I18n {
    pub langs: Vec<Lang>,
    pub cur: usize,
    base: usize,
}

fn add(langs: &mut Vec<Lang>, code: &str, text: &str) {
    let Ok(serde_json::Value::Object(obj)) = serde_json::from_str::<serde_json::Value>(text.trim_start_matches('\u{feff}')) else {
        return;
    };
    let idx = match langs.iter().position(|l| l.code == code) {
        Some(i) => i,
        None => {
            langs.push(Lang { code: code.to_string(), name: code.to_string(), map: HashMap::new() });
            langs.len() - 1
        }
    };
    for (k, v) in obj {
        if let serde_json::Value::String(s) = v {
            langs[idx].map.insert(k, s);
        }
    }
    if let Some(n) = langs[idx].map.get("_language_name") {
        langs[idx].name = n.clone();
    }
}

impl I18n {
    pub fn load() -> Self {
        let mut langs = Vec::new();
        add(&mut langs, "en", include_str!("../lang/en.json"));
        add(&mut langs, "cs", include_str!("../lang/cs.json"));
        if let Some(dir) = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.to_path_buf())) {
            if let Ok(rd) = std::fs::read_dir(dir) {
                for e in rd.flatten() {
                    let name = e.file_name().to_string_lossy().to_string();
                    if let Some(code) = name.strip_prefix("VideoClipper.").and_then(|r| r.strip_suffix(".json")) {
                        if let Ok(txt) = std::fs::read_to_string(e.path()) {
                            add(&mut langs, &code.to_lowercase(), &txt);
                        }
                    }
                }
            }
        }
        langs.sort_by_key(|l| l.name.to_lowercase());
        let base = langs.iter().position(|l| l.code == "en").unwrap_or(0);
        let sys = sys_locale::get_locale()
            .map(|l| l.split(['-', '_']).next().unwrap_or("en").to_lowercase())
            .unwrap_or_else(|| "en".into());
        let cur = langs.iter().position(|l| l.code == sys).unwrap_or(base);
        I18n { langs, cur, base }
    }

    pub fn t(&self, key: &str) -> String {
        self.langs[self.cur]
            .map
            .get(key)
            .or_else(|| self.langs[self.base].map.get(key))
            .cloned()
            .unwrap_or_else(|| key.to_string())
    }

    pub fn f(&self, key: &str, args: &[(&str, String)]) -> String {
        let mut s = self.t(key);
        for (k, v) in args {
            s = s.replace(&format!("{{{k}}}"), v);
        }
        s
    }
}
