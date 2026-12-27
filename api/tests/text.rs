//! Keeps the API's code and content/text/api in step, so a wrong key can't reach a client's e-mail.

use std::{
    collections::{BTreeSet, HashMap},
    fs,
    path::Path,
};

use regex::Regex;

/// Every source file without its comments and unit tests.
fn sources() -> Vec<(String, String)> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let files = fs::read_dir(dir).unwrap().map(|entry| entry.unwrap().path());
    files
        .map(|path| {
            let code = fs::read_to_string(&path).unwrap();
            let code = code.split("#[cfg(test)]\nmod tests").next().unwrap();
            let lines: Vec<_> = code.lines().filter(|line| !line.trim_start().starts_with("//")).collect();
            (path.file_name().unwrap().to_str().unwrap().to_owned(), lines.join("\n"))
        })
        .collect()
}

fn texts() -> HashMap<String, String> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../content/text/api");
    let locales = rust_i18n::try_load_locales(dir.to_str().unwrap(), |_| false, true).unwrap();
    locales["pl"].iter().map(|(key, text)| (key.to_string(), text.to_string())).collect()
}

/// What stands between the brackets opened just before `from`.
fn arguments(code: &str, from: usize) -> &str {
    let mut depth = 1;
    let end = code[from..].find(|c| {
        depth += match c {
            '(' => 1,
            ')' => -1,
            _ => 0,
        };
        depth == 0
    });
    &code[from..from + end.unwrap()]
}

#[test]
fn code_and_text_file_match() {
    let texts = texts();
    let call = Regex::new(r#"\bt!\(\s*(format!\()?"([^"]+)""#).unwrap();
    let argument = Regex::new(r"\b([a-z_]+) = ").unwrap();
    let placeholder = Regex::new(r"%\{([a-z_]+)\}").unwrap();
    let mut used = BTreeSet::new();
    for (file, code) in sources() {
        for found in call.captures_iter(&code) {
            // `format!("dates.months.{}", n)` stands for every key that starts like this.
            let key = found[2].split('{').next().unwrap().to_owned();
            let whole = found.get(1).is_none();
            let keys: Vec<_> =
                texts.keys().filter(|k| if whole { **k == key } else { k.starts_with(&key) }).cloned().collect();
            assert!(!keys.is_empty(), "{file}: no text for {key}");
            let given = arguments(&code, found.get(0).unwrap().start() + "t!(".len());
            let given: BTreeSet<_> = argument.captures_iter(given).map(|c| c[1].to_owned()).collect();
            for key in keys {
                let wanted: BTreeSet<_> = placeholder.captures_iter(&texts[&key]).map(|c| c[1].to_owned()).collect();
                assert!(wanted.is_subset(&given), "{key} uses {wanted:?}, {file} gives {given:?}");
                used.insert(key);
            }
        }
    }
    let unused: Vec<_> = texts.keys().filter(|key| !used.contains(*key)).collect();
    assert!(unused.is_empty(), "texts nobody uses: {unused:?}");
}

#[test]
fn no_polish_text_in_code() {
    let literal = Regex::new(r#""[^"\n]*[ąćęłńóśźżĄĆĘŁŃÓŚŹŻ][^"\n]*""#).unwrap();
    for (file, code) in sources() {
        let found: Vec<_> = literal.find_iter(&code).map(|m| m.as_str()).collect();
        assert!(found.is_empty(), "{file}: move to content/text/api: {found:#?}");
    }
}
