//! Resolve only siblings in the current native menu. Never press an intermediate command.
use crate::policy::{blocked_menu_item_reason_in_mode, plain_label};
use crate::protocol::DeliveryMode;
use crate::receipt::{ActionEffect, RefusalCode};

pub(super) fn invalid(reason: impl Into<String>) -> ActionEffect {
    ActionEffect::refused(RefusalCode::InvalidAction, reason)
}

fn normalized(s: &str) -> String {
    s.trim().replace("...", "…").to_lowercase()
}

pub(super) fn resolve<T>(
    mut parent: T,
    path: &[String],
    mode: DeliveryMode,
    mut children: impl FnMut(&T, usize) -> Result<Vec<(String, T)>, ActionEffect>,
    mut verify: impl FnMut(&T, &str, bool) -> Result<(), ActionEffect>,
) -> Result<(String, T), ActionEffect> {
    for (index, wanted) in path.iter().enumerate() {
        let items = children(&parent, index)?;
        let exact = items.iter().any(|(s, _)| s == wanted);
        let key = normalized(wanted);
        let mut hits =
            items.iter().enumerate().filter(|(_, (s, _))| if exact { s == wanted } else { normalized(s) == key });
        let hit = hits.next();
        let Some((i, _)) = hit.filter(|_| hits.next().is_none()) else {
            let why = if hit.is_some() { "ambiguous" } else { "not found" };
            let labels: Vec<_> = items.iter().map(|(s, _)| plain_label(s, 300)).collect();
            return Err(invalid(format!(
                "Menu level {} {:?} {why}. Available items: {labels:?}",
                index + 1,
                plain_label(wanted, 300)
            )));
        };
        let (label, item) = items.into_iter().nth(i).ok_or_else(|| invalid("menu changed"))?;
        if let Some(reason) = blocked_menu_item_reason_in_mode("menu_item", &label, None, mode) {
            return Err(ActionEffect::refused(RefusalCode::BlockedKeyChord, reason));
        }
        let leaf = index + 1 == path.len();
        verify(&item, &label, leaf)?;
        if leaf {
            return Ok((label, item));
        }
        parent = item;
    }
    Err(invalid("Menu path must not be empty"))
}

#[cfg(any(windows, test))]
pub(super) fn windows_label(raw: &str) -> String {
    let mut chars = raw.split('\t').next().unwrap_or_default().chars().peekable();
    let mut label = String::new();
    while let Some(ch) = chars.next() {
        if ch != '&' || chars.peek().is_none_or(|c| c.is_whitespace()) || chars.next_if_eq(&'&').is_some() {
            label.push(ch);
        }
    }
    label
}

#[cfg(any(target_os = "linux", test))]
pub(super) fn linux_item(role: &str) -> bool {
    matches!(role, "menu" | "menu item" | "check menu item" | "radio menu item")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_resolves_mnemonics_and_only_direct_siblings() {
        let path = ["File".into(), "Export As...".into(), "PDF".into()];
        let levels = |parent: &i32, _| {
            Ok(match parent {
                0 => vec![(windows_label("&File"), 1), ("PDF".into(), 9)],
                1 => vec![(windows_label("Export &As…"), 2)],
                2 => vec![(windows_label("&PDF\tCtrl+P"), 3)],
                _ => Vec::new(),
            })
        };
        assert_eq!(windows_label("Save && Exit"), "Save & Exit");
        let find = |path: &[String]| resolve(0, path, DeliveryMode::Background, levels, |_, _, _| Ok(()));
        assert_eq!(find(&path), Ok(("PDF".into(), 3)));
        let Err(ActionEffect::Refused { reason, .. }) = find(&["File".into(), "PDF".into()]) else { panic!() };
        assert!(reason.contains("level 2") && reason.contains("Export As…"));
    }

    #[test]
    fn linux_only_menu_roles_and_unambiguous_labels() {
        for role in ["menu", "menu item", "check menu item", "radio menu item"] {
            assert!(linux_item(role));
        }
        assert!(!linux_item("push button"));
        let find = |s: &str| {
            resolve(
                0,
                &[s.into()],
                DeliveryMode::Background,
                |_, _| {
                    Ok(vec![
                        ("zoom".into(), 1),
                        ("Zoom".into(), 2),
                        ("Copy".into(), 3),
                        ("View".into(), 4),
                        ("View".into(), 5),
                    ])
                },
                |_, _, _| Ok(()),
            )
        };
        assert_eq!(find("Zoom"), Ok(("Zoom".into(), 2)));
        for rejected in ["Zoo", "ZOOM", "View", ""] {
            assert!(find(rejected).is_err());
        }
        assert!(matches!(find("Copy"), Err(ActionEffect::Refused { code: RefusalCode::BlockedKeyChord, .. })));
    }

    #[test]
    fn disabled_parent_stops_before_descent() {
        let result = resolve(
            0,
            &["File".into(), "Save".into()],
            DeliveryMode::Background,
            |_, level| {
                assert_eq!(level, 0);
                Ok(vec![("File".into(), 1)])
            },
            |_, _, leaf| {
                assert!(!leaf);
                Err(invalid("disabled"))
            },
        );
        assert_eq!(result, Err(invalid("disabled")));
    }
}
