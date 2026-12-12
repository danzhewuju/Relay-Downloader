//! Small terminal helpers shared by the menu and the subcommands.

use std::io::{self, IsTerminal, Write};

use anyhow::{bail, Result};
use unicode_width::UnicodeWidthStr;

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

pub fn truncate(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let mut result = String::new();
    for character in text.chars().take(max_chars.saturating_sub(1)) {
        result.push(character);
    }
    result.push('…');
    result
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
    let total_width: usize = widths.iter().map(|width| width + 2).sum();
    println!("{}", "-".repeat(total_width.min(120)));
    for row in rows {
        println!("{}", format_row(row));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncation_keeps_char_boundaries() {
        assert_eq!(truncate("short", 10), "short");
        assert_eq!(truncate("中文目录/权重.bin", 6), "中文目录/…");
    }
}
