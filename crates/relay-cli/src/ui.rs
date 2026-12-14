//! Small terminal helpers shared by the menu and the subcommands.

use std::io::{self, IsTerminal, Write};

use anyhow::{bail, Result};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

pub fn is_interactive_terminal() -> bool {
    io::stdin().is_terminal() && io::stdout().is_terminal()
}

/// Read one line, treating an empty answer as the shown default.
pub fn read_line(prompt: &str, default: Option<&str>) -> Result<String> {
    print!("{prompt}");
    if let Some(default) = default {
        if !default.is_empty() {
            print!(" [{default}]");
        }
    }
    print!("：");
    io::stdout().flush()?;
    let mut line = String::new();
    let read = io::stdin().read_line(&mut line)?;
    if read == 0 {
        bail!("输入已结束");
    }
    let trimmed = line.trim();
    if trimmed.is_empty() {
        Ok(default.unwrap_or("").to_owned())
    } else {
        Ok(trimmed.to_owned())
    }
}

pub fn wait_for_enter() -> Result<()> {
    let mut line = String::new();
    if io::stdin().read_line(&mut line)? == 0 {
        bail!("输入已结束");
    }
    Ok(())
}

pub fn read_password(prompt: &str) -> Result<String> {
    if !io::stdin().is_terminal() {
        bail!("当前不是交互终端，无法隐藏输入密码");
    }
    // Use Rust's console-aware stdout instead of writing UTF-8 bytes to CONOUT$
    // through rpassword's default prompt writer on Windows.
    let config = rpassword::ConfigBuilder::new()
        .output_writer(io::stdout())
        .build();
    Ok(rpassword::prompt_password_with_config(
        format!("{prompt}："),
        config,
    )?)
}

pub fn confirm(prompt: &str, default_yes: bool) -> Result<bool> {
    let hint = if default_yes { "Y/n" } else { "y/N" };
    let answer = read_line(&format!("{prompt} ({hint})"), None)?;
    match answer.trim().to_lowercase().as_str() {
        "" => Ok(default_yes),
        "y" | "yes" | "是" => Ok(true),
        "n" | "no" | "否" => Ok(false),
        _ => {
            println!("无法识别，按默认值处理。");
            Ok(default_yes)
        }
    }
}

/// Keep both the model name and the shard number / extension visible.
fn shorten_path(text: &str, columns: usize) -> String {
    if text.width() <= columns {
        return text.to_owned();
    }
    let mut left = 0;
    let mut used = 0;
    // Leave room for a complete "00001-of-00002.gguf" suffix on narrow screens.
    let prefix_limit = (columns / 2).min(columns.saturating_sub(20).max(4));
    for c in text.chars() {
        let width = c.width().unwrap_or(0);
        if used + width > prefix_limit {
            break;
        }
        left += c.len_utf8();
        used += width;
    }
    let mut right = text.len();
    for c in text[left..].chars().rev() {
        let width = c.width().unwrap_or(0);
        if used + width + 1 > columns {
            break;
        }
        right -= c.len_utf8();
        used += width;
    }
    format!("{}…{}", &text[..left], &text[right..])
}

/// Only shorten paths in terminal lists. Details and piped output stay complete.
pub fn print_listing(
    headers: &[&str],
    mut rows: Vec<Vec<String>>,
    path_column: usize,
    numbered: bool,
) {
    if io::stdout().is_terminal() {
        let width = console::Term::stdout()
            .size_checked()
            .map_or(100, |(_, w)| w as usize);
        let fixed: usize = headers
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != path_column)
            .map(|(i, header)| {
                rows.iter()
                    .map(|row| row[i].width())
                    .max()
                    .unwrap_or(0)
                    .max(header.width())
                    + 2
            })
            .sum();
        let space = width
            .saturating_sub(fixed + if numbered { 6 } else { 0 })
            .max(12);
        for row in &mut rows {
            row[path_column] = shorten_path(&row[path_column], space);
        }
    }
    if numbered {
        let mut headers = headers.to_vec();
        headers.insert(0, "序号");
        for (index, row) in rows.iter_mut().enumerate() {
            row.insert(0, (index + 1).to_string());
        }
        print_table(&headers, &rows);
    } else {
        print_table(headers, &rows);
    }
}

/// Very small fixed-width table renderer (display-width aware for CJK).
pub fn print_table(headers: &[&str], rows: &[Vec<String>]) {
    let mut widths: Vec<usize> = headers
        .iter()
        .map(|header| UnicodeWidthStr::width(*header))
        .collect();
    for row in rows {
        for (index, cell) in row.iter().enumerate() {
            if index < widths.len() {
                widths[index] = widths[index].max(UnicodeWidthStr::width(cell.as_str()));
            }
        }
    }
    let format_row = |cells: &[String]| {
        let mut line = String::new();
        for (index, width) in widths.iter().enumerate() {
            let cell = cells.get(index).map(String::as_str).unwrap_or("");
            line.push_str(cell);
            let padding = width.saturating_sub(UnicodeWidthStr::width(cell));
            line.extend(std::iter::repeat(' ').take(padding + 2));
        }
        line.trim_end().to_owned()
    };

    let header_cells: Vec<String> = headers.iter().map(|header| (*header).to_owned()).collect();
    println!("{}", format_row(&header_cells));
    let total_width = widths.iter().sum::<usize>() + 2 * widths.len().saturating_sub(1);
    println!("{}", "-".repeat(total_width.min(120)));
    for row in rows {
        println!("{}", format_row(row));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncation_fits_terminal_cells_and_preserves_the_suffix() {
        assert_eq!(shorten_path("short", 10), "short");
        let path = shorten_path("中文目录/模型权重-00002.gguf", 20);
        assert!(path.width() <= 20);
        assert!(path.starts_with("中文"));
        assert!(path.ends_with("002.gguf"));
        let shard = shorten_path("Qwen4-35B-A3B-Q4_K_M-00001-of-00002.gguf", 26);
        assert!(shard.ends_with("00001-of-00002.gguf"));
    }
}
