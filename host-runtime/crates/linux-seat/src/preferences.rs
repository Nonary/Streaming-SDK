//! Steam can attempt an online login despite -offlinemode. Build only the
//! remembered-user preferences for the isolated view, never a credential
//! store. Refuse unknown layouts instead of copying arbitrary profile data.
/// Verify the requested mode regardless of VDF whitespace and
/// key ordering. Every listed user must match to prevent a login fallback.
pub(crate) fn selected(text: &str, online: bool) -> bool {
    parse(text, true, online).is_some()
}

pub(crate) fn view(text: &str, online: bool) -> Option<String> {
    parse(text, false, online)
}

fn parse(text: &str, verify: bool, online: bool) -> Option<String> {
    let flag = if online { "0" } else { "1" };
    let mut lines = text
        .trim_start_matches('\u{feff}')
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if lines.next()? != r#""users""# || lines.next()? != "{" {
        return None;
    }
    let mut out = String::from("\"users\"\n{\n");
    let mut count = 0;
    loop {
        let id = lines.next()?;
        if id == "}" {
            break;
        }
        let number = id.strip_prefix('"')?.strip_suffix('"')?;
        if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) || lines.next()? != "{"
        {
            return None;
        }
        out.push_str(&format!("\t{id}\n\t{{\n"));
        let mut name = false;
        let mut wants_offline = false;
        loop {
            let line = lines.next()?;
            if line == "}" {
                break;
            }
            let (key, value) = line.split_once(char::is_whitespace)?;
            let value = value.trim_start().strip_prefix('"')?.strip_suffix('"')?;
            if !key.starts_with('"') || !key.ends_with('"') || value.contains('\0') {
                return None;
            }
            match key.trim_matches('"').to_ascii_lowercase().as_str() {
                "wantsofflinemode" => {
                    if verify && (value != flag || wants_offline) {
                        return None;
                    }
                    wants_offline = true;
                    continue;
                }
                "skipofflinemodewarning" => continue,
                "accountname" => name = !value.is_empty(),
                "personaname" | "rememberpassword" | "autologin" | "mostrecent" | "timestamp"
                | "allowautologin" => (),
                _ => return None,
            }
            out.push_str(&format!("\t\t{key}\t\t\"{value}\"\n"));
        }
        if !name || (verify && !wants_offline) {
            return None;
        }
        out.push_str(&format!("\t\t\"WantsOfflineMode\"\t\t\"{flag}\"\n\t\t\"SkipOfflineModeWarning\"\t\t\"{flag}\"\n\t}}\n"));
        count += 1;
    }
    out.push_str("}\n");
    (count > 0 && lines.next().is_none()).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn offline(text: &str) -> Option<String> {
        super::view(text, false)
    }
    fn selected(text: &str) -> bool {
        super::selected(text, false)
    }
    #[test]
    fn offline_view_preserves_user_selection_and_rejects_unknown_data() {
        let one = "\"1\"\n{\n\"AccountName\" \"test\"\n\"WantsOfflineMode\" \"0\"\n\"AutoLogin\" \"1\"\n}";
        let two = "\"2\"\n{\n\"AccountName\" \"second\"\n}";
        let text = format!("\"users\"\n{{\n{one}\n{two}\n}}");
        let view = offline(&text).unwrap();
        assert!(!selected(&text));
        let online = super::view(&view, true).unwrap();
        assert!(super::selected(&online, true));
        assert!(!selected(&online));
        assert_eq!(offline(&online).unwrap(), view);
        assert!(selected(&view.replace('\t', " ").replace('\n', "\r\n")));
        assert!(!selected(&view.replacen(
            "\"WantsOfflineMode\"\t\t\"1\"",
            "\"WantsOfflineMode\" \"0\"",
            1
        )));
        assert_eq!(offline(&view).unwrap(), view);
        assert_eq!(view.matches("\"WantsOfflineMode\"\t\t\"1\"").count(), 2);
        assert_eq!(
            view.matches("\"SkipOfflineModeWarning\"\t\t\"1\"").count(),
            2
        );
        assert!(view.contains("\"AutoLogin\"\t\t\"1\""));
        assert!(offline(&text.replace("AutoLogin", "Unknown")).is_none());
        assert!(offline(&text[..text.len() - 1]).is_none());
    }
}
