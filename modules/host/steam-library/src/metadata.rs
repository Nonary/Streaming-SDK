//! Optional, bounded Steam app classification and play-history sidecars.
use crate::{
    Game,
    keyvalues::{self, Value},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
};
use vibeshine_sdk::{library::LibraryEntryKind, logging::Logger};
const APPINFO_MAGIC: u32 = 0x0756_4429;
const MAX_APPINFO_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const MAX_APPINFO_STRING_TABLE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_APPINFO_KEYS: usize = 100_000;
const MAX_APPINFO_KEY_BYTES: usize = 8_192;
const MAX_APPINFO_RECORD_BYTES: u32 = 16 * 1024 * 1024;
const MAX_APPINFO_RECORDS: usize = 2_000_000;
const MAX_LOCALCONFIG_BYTES: u64 = 16 * 1024 * 1024;
const MAX_LOCALCONFIG_TOKEN_BYTES: usize = 64 * 1024;
const MAX_ROOTS: usize = 64;
const MAX_ACCOUNTS: usize = 64;

/// Sidecars are optional. A failure leaves manifest-derived metadata intact and
/// marks the inventory partial; the user sees a diagnostic warning.
pub fn augment(games: &mut [Game], roots: &[PathBuf], logger: &Logger) -> bool {
    let mut seen = BTreeSet::new();
    let mut failed = roots.len() > MAX_ROOTS;
    for root in roots.iter().take(MAX_ROOTS) {
        let root = if root
            .file_name()
            .is_some_and(|s| s.eq_ignore_ascii_case("steamapps"))
        {
            root.parent().unwrap_or(root)
        } else {
            root
        };
        let Ok(root) = root.canonicalize() else {
            continue;
        };
        if !seen.insert(root.clone()) {
            continue;
        }
        let appinfo = root.join("appcache/appinfo.vdf");
        match appinfo.try_exists() {
            Ok(true) if read_appinfo(&appinfo, games).is_err() => failed = true,
            Err(_) => failed = true,
            _ => {}
        }
        let userdata = root.join("userdata");
        if userdata.try_exists().unwrap_or_else(|_| {
            failed = true;
            false
        }) {
            match fs::read_dir(userdata) {
                Ok(entries) => {
                    let mut count = 0;
                    for entry in entries {
                        let Ok(entry) = entry else {
                            failed = true;
                            continue;
                        };
                        if entry.file_name().to_string_lossy().parse::<u32>().is_err() {
                            continue;
                        }
                        count += 1;
                        if count > MAX_ACCOUNTS {
                            failed = true;
                            break;
                        }
                        let path = entry.path().join("config/localconfig.vdf");
                        match path.try_exists() {
                            Ok(true) if read_history(&path, games).is_err() => failed = true,
                            Err(_) => failed = true,
                            _ => {}
                        }
                    }
                }
                Err(_) => failed = true,
            }
        }
    }
    if failed {
        let _ = logger.log_warning(
            "Steam metadata was incomplete",
            "A Steam metadata file could not be read or parsed within its limits",
            "Some application types or recent-play times use manifest defaults",
        );
    }
    !failed
}

fn read_history(path: &Path, games: &mut [Game]) -> Result<(), String> {
    let mut file = crate::open_regular(path).map_err(|e| e.to_string())?;
    let metadata = file.metadata().map_err(|e| e.to_string())?;
    if !metadata.is_file() || metadata.len() > MAX_LOCALCONFIG_BYTES {
        return Err("invalid localconfig size".into());
    }
    let mut bytes = Vec::new();
    file.by_ref()
        .take(MAX_LOCALCONFIG_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() as u64 != metadata.len() {
        return Err("localconfig changed during read".into());
    }
    let document = keyvalues::parse_bounded_with_token_limit(
        std::str::from_utf8(&bytes).map_err(|_| "invalid localconfig UTF-8")?,
        MAX_LOCALCONFIG_BYTES as usize,
        MAX_LOCALCONFIG_TOKEN_BYTES,
    )?;
    let apps = document
        .field("UserLocalConfigStore")?
        .field("Software")?
        .field("Valve")?
        .field("Steam")?
        .field("apps")?;
    let mut failed = false;
    for game in games {
        if let Ok(app) = apps.field(&game.app_id.to_string())
            && let Ok(value) = app.field("LastPlayed")
        {
            match value.text().ok().and_then(|s| s.parse::<u64>().ok()) {
                Some(value) if value > 0 => {
                    game.last_played = Some(game.last_played.unwrap_or(0).max(value))
                }
                Some(_) => {}
                None => failed = true,
            }
        }
    }
    if failed {
        Err("invalid last-played timestamp".into())
    } else {
        Ok(())
    }
}

fn read_appinfo(path: &Path, games: &mut [Game]) -> Result<(), String> {
    let mut file = crate::open_regular(path).map_err(|e| e.to_string())?;
    let metadata = file.metadata().map_err(|e| e.to_string())?;
    let length = metadata.len();
    if !metadata.is_file() || !(20..=MAX_APPINFO_BYTES).contains(&length) {
        return Err("invalid appinfo size".into());
    }
    let mut header = [0; 16];
    file.read_exact(&mut header).map_err(|e| e.to_string())?;
    if read_u32(&header, 0)? != APPINFO_MAGIC {
        return Err("unsupported appinfo version".into());
    }
    let table_offset = read_u64(&header, 8)?;
    if table_offset < 16
        || table_offset > length - 4
        || length - table_offset > MAX_APPINFO_STRING_TABLE_BYTES
    {
        return Err("invalid string table offset".into());
    }
    file.seek(SeekFrom::Start(table_offset))
        .map_err(|e| e.to_string())?;
    let mut table = vec![0; (length - table_offset) as usize];
    file.read_exact(&mut table).map_err(|e| e.to_string())?;
    let (keys, end) = parse_string_table(&table)?;
    if table[end..].iter().any(|b| *b != 0) {
        return Err("invalid string table trailer".into());
    }
    let wanted: BTreeMap<u32, usize> = games
        .iter()
        .enumerate()
        .map(|(i, g)| (g.app_id, i))
        .collect();
    let mut found = BTreeSet::new();
    let mut updates = Vec::new();
    let mut offset = 16u64;
    let mut records = 0;
    file.seek(SeekFrom::Start(offset))
        .map_err(|e| e.to_string())?;
    while offset < table_offset {
        if table_offset - offset < 4 {
            return Err("truncated appinfo index".into());
        }
        let mut b = [0; 4];
        file.read_exact(&mut b).map_err(|e| e.to_string())?;
        let id = u32::from_le_bytes(b);
        offset += 4;
        if id == 0 {
            validate_zero_padding(&mut file, offset, table_offset)?;
            break;
        }
        if table_offset - offset < 4 {
            return Err("truncated appinfo record".into());
        }
        file.read_exact(&mut b).map_err(|e| e.to_string())?;
        offset += 4;
        let size = u32::from_le_bytes(b);
        records += 1;
        if records > MAX_APPINFO_RECORDS || size < 60 {
            return Err("invalid appinfo record".into());
        }
        let end = offset
            .checked_add(size as u64)
            .filter(|end| *end <= table_offset)
            .ok_or("appinfo record exceeds boundary")?;
        if let Some(&index) = wanted.get(&id) {
            if !found.insert(id) || size - 60 > MAX_APPINFO_RECORD_BYTES {
                return Err("invalid or duplicate appinfo record".into());
            }
            file.seek(SeekFrom::Current(60))
                .map_err(|e| e.to_string())?;
            let mut data = vec![0; (size - 60) as usize];
            file.read_exact(&mut data).map_err(|e| e.to_string())?;
            let (kind, _) = appinfo_fields(&data, &keys)?;
            updates.push((index, kind));
        }
        file.seek(SeekFrom::Start(end)).map_err(|e| e.to_string())?;
        offset = end;
    }
    for (index, kind) in updates {
        // Steam applications are also user-launchable; known runtime IDs remain tools.
        games[index].kind = if (kind.eq_ignore_ascii_case("game")
            || kind.eq_ignore_ascii_case("application"))
            && !matches!(
                games[index].app_id,
                228980 | 1070560 | 1391110 | 1628350 | 1824220 | 1493710 | 4183110
            ) {
            LibraryEntryKind::Game
        } else {
            LibraryEntryKind::Tool
        };
    }
    Ok(())
}

fn appinfo_fields(data: &[u8], keys: &[String]) -> Result<(String, Option<String>), String> {
    let mut cursor = 0;
    let mut nodes = 0;
    let root = parse_binary_object(data, &mut cursor, data.len(), keys, 0, &mut nodes)?;
    if cursor != data.len() {
        return Err("Steam appinfo record has trailing binary data".into());
    }
    let metadata = root.field("appinfo").unwrap_or(&root);
    let common = metadata.field("common")?;
    let app_type = common.field("type")?.text()?.trim();
    if app_type.is_empty() || app_type.len() > 64 || app_type.chars().any(char::is_control) {
        return Err("Steam appinfo type is invalid".into());
    }
    let name = common
        .field("name")
        .ok()
        .and_then(|value| value.text().ok());
    let name = name
        .map(str::trim)
        .filter(|name| !name.is_empty() && name.len() <= 160 && !name.chars().any(char::is_control))
        .map(str::to_owned);
    Ok((app_type.to_owned(), name))
}

fn parse_string_table(bytes: &[u8]) -> Result<(Vec<String>, usize), String> {
    let count = read_u32(bytes, 0)? as usize;
    if count > MAX_APPINFO_KEYS {
        return Err("Steam appinfo has too many string keys".into());
    }
    let mut offset = 4;
    let mut keys = Vec::with_capacity(count);
    for _ in 0..count {
        let key = read_cstring(bytes, &mut offset, bytes.len(), MAX_APPINFO_KEY_BYTES)?;
        keys.push(key.to_ascii_lowercase());
    }
    Ok((keys, offset))
}

fn parse_binary_object(
    bytes: &[u8],
    offset: &mut usize,
    end: usize,
    keys: &[String],
    depth: usize,
    nodes: &mut usize,
) -> Result<Value, String> {
    if depth > 16 {
        return Err("Steam appinfo nesting exceeds 16".into());
    }
    let mut values = BTreeMap::new();
    loop {
        let kind = *bytes
            .get(*offset)
            .filter(|_| *offset < end)
            .ok_or("unterminated Steam appinfo object")?;
        *offset += 1;
        if kind == 0x08 {
            return Ok(Value::Object(values));
        }
        *nodes += 1;
        if *nodes > 32_768 {
            return Err("Steam appinfo record has too many values".into());
        }
        let key_index = read_u32(bytes, *offset)? as usize;
        *offset += 4;
        let key = keys
            .get(key_index)
            .ok_or("Steam appinfo references an unknown key")?
            .clone();
        let value = match kind {
            0x00 => parse_binary_object(bytes, offset, end, keys, depth + 1, nodes)?,
            0x01 => Value::Text(read_cstring(bytes, offset, end, MAX_APPINFO_KEY_BYTES)?),
            0x02 | 0x03 | 0x04 | 0x06 => {
                let value = read_u32(bytes, *offset)?;
                *offset += 4;
                Value::Text(value.to_string())
            }
            0x05 => Value::Text(read_wide_string(bytes, offset, end)?),
            0x07 | 0x0a => {
                let value = read_u64(bytes, *offset)?;
                *offset += 8;
                Value::Text(value.to_string())
            }
            0x09 => {
                let raw = read_u64(bytes, *offset)?;
                *offset += 8;
                Value::Text((raw as i64).to_string())
            }
            _ => return Err("Steam appinfo uses an unsupported binary value type".into()),
        };
        if values.insert(key, value).is_some() {
            return Err("Steam appinfo record has duplicate keys".into());
        }
    }
}

fn read_cstring(
    bytes: &[u8],
    offset: &mut usize,
    end: usize,
    max_bytes: usize,
) -> Result<String, String> {
    let begin = *offset;
    while *offset < end && bytes[*offset] != 0 {
        *offset += 1;
        if *offset - begin > max_bytes {
            return Err("Steam appinfo string exceeds its byte limit".into());
        }
    }
    if *offset >= end {
        return Err("unterminated Steam appinfo string".into());
    }
    let value = std::str::from_utf8(&bytes[begin..*offset])
        .map_err(|_| "Steam appinfo string is not UTF-8")?
        .to_owned();
    *offset += 1;
    Ok(value)
}

fn read_wide_string(bytes: &[u8], offset: &mut usize, end: usize) -> Result<String, String> {
    let mut units = Vec::new();
    while offset.checked_add(1).is_some_and(|next| next < end) {
        let unit = u16::from_le_bytes([bytes[*offset], bytes[*offset + 1]]);
        *offset += 2;
        if unit == 0 {
            return Ok(String::from_utf16_lossy(&units));
        }
        units.push(unit);
        if units.len() > MAX_APPINFO_KEY_BYTES {
            return Err("Steam appinfo wide string exceeds its byte limit".into());
        }
    }
    Err("unterminated Steam appinfo wide string".into())
}

fn read_u32(bytes: &[u8], offset: usize) -> Result<u32, String> {
    let value = bytes
        .get(offset..offset + 4)
        .ok_or("truncated Steam appinfo u32")?;
    Ok(u32::from_le_bytes(
        value.try_into().expect("four-byte slice"),
    ))
}

fn read_u64(bytes: &[u8], offset: usize) -> Result<u64, String> {
    let value = bytes
        .get(offset..offset + 8)
        .ok_or("truncated Steam appinfo u64")?;
    Ok(u64::from_le_bytes(
        value.try_into().expect("eight-byte slice"),
    ))
}

fn validate_zero_padding(file: &mut File, mut start: u64, end: u64) -> Result<(), String> {
    let mut buffer = [0u8; 4096];
    while start < end {
        let length = (end - start).min(buffer.len() as u64) as usize;
        file.read_exact(&mut buffer[..length])
            .map_err(|error| error.to_string())?;
        if buffer[..length].iter().any(|byte| *byte != 0) {
            return Err("Steam appinfo has data after its record terminator".into());
        }
        start += length as u64;
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn game(id: u32) -> Game {
        Game {
            app_id: id,
            name: "fixture".into(),
            install_directory: PathBuf::new(),
            kind: LibraryEntryKind::Game,
            last_played: None,
        }
    }
    fn fixture() -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "vibeshine-steam-meta-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&path).unwrap();
        path
    }
    fn appinfo(path: &Path, entries: &[(u32, &str)]) {
        let mut data = Vec::new();
        for (id, kind) in entries {
            let mut object = vec![0];
            object.extend(0u32.to_le_bytes());
            object.push(0);
            object.extend(1u32.to_le_bytes());
            object.push(1);
            object.extend(2u32.to_le_bytes());
            object.extend(kind.as_bytes());
            object.push(0);
            object.extend([8, 8, 8]);
            data.extend(id.to_le_bytes());
            data.extend(((60 + object.len()) as u32).to_le_bytes());
            data.extend([0u8; 60]);
            data.extend(object);
        }
        data.extend(0u32.to_le_bytes());
        let mut bytes = Vec::new();
        bytes.extend(APPINFO_MAGIC.to_le_bytes());
        bytes.extend(1u32.to_le_bytes());
        bytes.extend(((16 + data.len()) as u64).to_le_bytes());
        bytes.extend(data);
        bytes.extend(3u32.to_le_bytes());
        bytes.extend(b"appinfo\0common\0type\0");
        fs::write(path, bytes).unwrap();
    }
    #[test]
    fn metadata_reads_types_and_latest_history() {
        let root = fixture();
        let cache = root.join("appinfo.vdf");
        appinfo(&cache, &[(42, "tool"), (77, "game"), (88, "application")]);
        let mut games = [game(42), game(77), game(88)];
        read_appinfo(&cache, &mut games).unwrap();
        assert_eq!(games[0].kind, LibraryEntryKind::Tool);
        assert_eq!(games[1].kind, LibraryEntryKind::Game);
        assert_eq!(games[2].kind, LibraryEntryKind::Game);
        let history = root.join("localconfig.vdf");
        fs::write(&history, "UserLocalConfigStore { Software { Valve { Steam { apps { 42 { LastPlayed 100 } 77 { LastPlayed 200 } } } } } }").unwrap();
        read_history(&history, &mut games).unwrap();
        fs::write(&history, "UserLocalConfigStore { Software { Valve { Steam { apps { 42 { LastPlayed 90 } 77 { LastPlayed 300 } } } } } }").unwrap();
        read_history(&history, &mut games).unwrap();
        assert_eq!(games[0].last_played, Some(100));
        assert_eq!(games[1].last_played, Some(300));
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn public_provider_keeps_appinfo_application_importable() {
        use vibeshine_sdk::{
            library::{LibraryCoverage, LibraryProvider},
            outcome::Decision,
        };
        let root = fixture();
        fs::create_dir_all(root.join("steamapps/common/Application")).unwrap();
        fs::create_dir_all(root.join("appcache")).unwrap();
        fs::write(
            root.join("steamapps/libraryfolders.vdf"),
            format!("libraryfolders {{ 0 {{ path \"{}\" }} }}", root.display()),
        )
        .unwrap();
        fs::write(
            root.join("steamapps/appmanifest_42.acf"),
            "AppState { appid 42 name Application installdir Application type Application }",
        )
        .unwrap();
        appinfo(&root.join("appcache/appinfo.vdf"), &[(42, "Application")]);
        let provider = crate::SteamProvider::new(vec![root.clone()]);
        let mut decision = Decision::default();
        let snapshot = provider
            .discover(&Logger::new(|_| Ok(())), &mut decision)
            .unwrap();
        assert_eq!(snapshot.coverage, LibraryCoverage::Complete);
        assert_eq!(snapshot.entries[0].kind, LibraryEntryKind::Game);
        assert!(decision.validate().is_ok());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn malformed_sidecars_leave_fallback_and_recover() {
        let root = fixture();
        let cache = root.join("appinfo.vdf");
        let mut games = [game(42)];
        appinfo(&cache, &[(42, "tool")]);
        let mut bytes = fs::read(&cache).unwrap();
        bytes.truncate(30);
        fs::write(&cache, bytes).unwrap();
        assert!(read_appinfo(&cache, &mut games).is_err());
        assert_eq!(games[0].kind, LibraryEntryKind::Game);
        appinfo(&cache, &[(42, "tool")]);
        read_appinfo(&cache, &mut games).unwrap();
        assert_eq!(games[0].kind, LibraryEntryKind::Tool);
        let history = root.join("localconfig.vdf");
        fs::write(&history, "broken {").unwrap();
        assert!(read_history(&history, &mut games).is_err());
        assert_eq!(games[0].last_played, None);
        fs::write(&history, "UserLocalConfigStore { Software { Valve { Steam { apps { 42 { LastPlayed 123 } } } } } }").unwrap();
        read_history(&history, &mut games).unwrap();
        assert_eq!(games[0].last_played, Some(123));
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn dropped_warning_keeps_fallback_and_later_scan_recovers() {
        let root = fixture();
        fs::create_dir_all(root.join("appcache")).unwrap();
        let path = root.join("appcache/appinfo.vdf");
        fs::write(&path, b"broken").unwrap();
        let mut games = [game(42)];
        let logger = Logger::new(|_| Err(std::io::Error::other("diagnostic sink unavailable")));
        augment(&mut games, std::slice::from_ref(&root), &logger);
        assert_eq!(games[0].kind, LibraryEntryKind::Game);
        appinfo(&path, &[(42, "tool")]);
        augment(&mut games, std::slice::from_ref(&root), &logger);
        assert_eq!(games[0].kind, LibraryEntryKind::Tool);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[ignore = "reads the current user's optional Steam installation"]
    fn local_steam_sidecars_parse() {
        let root = PathBuf::from(std::env::var_os("HOME").unwrap()).join(".local/share/Steam");
        let mut games: Vec<Game> = fs::read_dir(root.join("steamapps"))
            .unwrap()
            .flatten()
            .filter_map(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .strip_prefix("appmanifest_")?
                    .strip_suffix(".acf")?
                    .parse::<u32>()
                    .ok()
            })
            .map(game)
            .collect();
        assert!(!games.is_empty());
        read_appinfo(&root.join("appcache/appinfo.vdf"), &mut games).unwrap();
        for entry in fs::read_dir(root.join("userdata")).unwrap().flatten() {
            let path = entry.path().join("config/localconfig.vdf");
            if path.is_file() {
                read_history(&path, &mut games).unwrap();
            }
        }
    }
}
