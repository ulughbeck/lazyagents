//! Interactive approval prompts. Stored policies live in crate::permissions.
use super::output::{compact_line, detail_lines, display_width};
use crate::acp::PermissionOption;
use anyhow::Result;
use inquire::{InquireError, Select};

pub(super) fn select(
    title: &str,
    options: &[PermissionOption],
    details: &str,
) -> Result<Option<String>> {
    let title = compact_line(title, display_width()).to_lowercase();
    let prompt = format!("permission ({title}):");
    let mut choices = options
        .iter()
        .map(|option| PermissionChoice {
            id: Some(option.id.clone()),
            inspect: false,
            kind: option.kind.clone(),
            label: {
                let label = option.label.to_lowercase();
                let suffix = format!(" {title}");
                compact_line(
                    label.strip_suffix(&suffix).unwrap_or(&label),
                    display_width(),
                )
            },
        })
        .collect::<Vec<_>>();
    choices.sort_by_key(|choice| permission_rank(&choice.kind));
    choices.insert(
        0,
        PermissionChoice {
            id: None,
            inspect: false,
            kind: "cancel".into(),
            label: "cancel".into(),
        },
    );
    if !details.is_empty() {
        choices.push(PermissionChoice {
            id: None,
            inspect: true,
            kind: String::new(),
            label: "read details".into(),
        });
    }
    loop {
        let choice =
            match crate::prompts::select(Select::new(&prompt, choices.clone()).with_render_config(
                crate::prompts::theme().with_answered_prompt_prefix(inquire::ui::Styled::new(">")),
            )) {
                Ok(choice) => choice,
                Err(InquireError::OperationCanceled) => return Ok(None),
                Err(error) => return Err(error.into()),
            };
        if choice.inspect {
            inspect_details(details)?;
        } else {
            return Ok(choice.id);
        }
    }
}

#[derive(Clone)]
struct PermissionChoice {
    inspect: bool,
    id: Option<String>,
    kind: String,
    label: String,
}

impl std::fmt::Display for PermissionChoice {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.label)
    }
}

fn permission_rank(kind: &str) -> u8 {
    match kind {
        "reject_once" => 0,
        "reject_always" => 1,
        "allow_once" => 2,
        "allow_always" => 3,
        _ => 4,
    }
}

fn inspect_details(text: &str) -> Result<()> {
    let lines = detail_lines(text, display_width());
    let height = crossterm::terminal::size()
        .map(|(_, rows)| usize::from(rows).saturating_sub(5).clamp(1, 18))
        .unwrap_or(18);
    let pages = lines.chunks(height).collect::<Vec<_>>();
    for (index, page) in pages.iter().enumerate() {
        for line in *page {
            println!("  {line}");
        }
        let choices = if index + 1 < pages.len() {
            vec!["Next page", "Back to permission"]
        } else {
            vec!["Back to permission"]
        };
        match crate::prompts::select(Select::new("Details", choices)) {
            Ok("Next page") => {}
            Ok(_) | Err(InquireError::OperationCanceled) => break,
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}
