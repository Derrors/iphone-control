//! The guide's menus on Windows: numbered lines (the Unix raw-mode menu needs termios)

/// Ctrl-C ends the program here, so a menu is never cancelled; the guide asks about it all the same
#[derive(Debug, PartialEq)]
#[allow(dead_code)]
pub(super) enum Cancelled {
    Escape,
    Interrupt,
}

impl std::fmt::Display for Cancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("setup cancelled")
    }
}

impl std::error::Error for Cancelled {}

pub(super) fn ask_yes(prompt: &str, default: bool) -> anyhow::Result<bool> {
    let hint = if default { "[Y/n]" } else { "[y/N]" };
    loop {
        let a = crate::read_line(&format!("{prompt} {hint} "))?.to_ascii_lowercase();
        match a.as_str() {
            "" => return Ok(default),
            "y" | "yes" | "是" | "好" => return Ok(true),
            "n" | "no" | "否" | "不" => return Ok(false),
            _ => println!("{}", ictl_l10n::tr!("  输入 y 或 n", "  Enter y or n")),
        }
    }
}

pub(super) fn choose(prompt: &str, options: &[&str], default: usize) -> anyhow::Result<usize> {
    anyhow::ensure!(!options.is_empty() && default < options.len(), "invalid menu default");
    println!("{prompt}");
    for (i, option) in options.iter().enumerate() {
        println!("  {}) {option}{}", i + 1, if i == default { ictl_l10n::tr!("（默认）", " (default)") } else { "" });
    }
    loop {
        let a = crate::read_line(ictl_l10n::tr!("选择: ", "Choice: "))?;
        if a.is_empty() {
            return Ok(default);
        }
        match a.parse::<usize>() {
            Ok(n) if (1..=options.len()).contains(&n) => return Ok(n - 1),
            _ => println!("{}", ictl_l10n::trf!("  输入 1 到 {}", "  Enter 1 to {}", options.len())),
        }
    }
}
