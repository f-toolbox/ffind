use clap::{ArgGroup, Parser, ValueEnum};
use std::path::PathBuf;

use crate::color::ColorMode;

#[derive(Debug, Copy, Clone, PartialEq, Eq, ValueEnum)]
pub enum EntryType {
    #[value(name = "f", alias = "file")]
    File,
    #[value(name = "d", alias = "dir", alias = "directory")]
    Directory,
    #[value(name = "l", alias = "symlink")]
    Symlink,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, ValueEnum)]
pub enum SortBy {
    Size,
    Mtime,
    Name,
    Lines,
    Score,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, ValueEnum)]
pub enum HashAlgorithm {
    Crc32,
    Sha256,
}

#[derive(Parser, Debug)]
#[command(
    name = "ffind",
    version,
    about = "High-performance multi-threaded file finder",
    group(
        ArgGroup::new("matching-mode")
            .args(["exact", "glob", "regex", "fuzzy"])
            .multiple(false)
    )
)]
pub struct Cli {
    #[arg(value_name = "PATTERN")]
    pub pattern: Option<String>,

    #[arg(value_name = "PATH", conflicts_with = "files_from")]
    pub path: Option<PathBuf>,

    #[arg(long = "files-from", value_name = "PATH")]
    pub files_from: Option<PathBuf>,

    #[arg(short = 't', long = "type", value_name = "TYPE", value_delimiter = ',')]
    pub entry_type: Vec<EntryType>,

    #[arg(short = 'e', long = "extension", value_name = "EXT")]
    pub extension: Vec<String>,

    #[arg(short = 'C', long = "contains", value_name = "TEXT")]
    pub contains: Option<String>,

    #[arg(long = "size", value_name = "SIZE", allow_hyphen_values = true)]
    pub size: Option<String>,

    #[arg(long = "changed", value_name = "DURATION", allow_hyphen_values = true)]
    pub changed: Option<String>,

    #[arg(
        long = "newer-than",
        value_name = "AGE|DATE",
        allow_hyphen_values = true,
        conflicts_with_all = ["changed", "older_than"]
    )]
    pub newer_than: Option<String>,

    #[arg(
        long = "older-than",
        value_name = "AGE|DATE",
        allow_hyphen_values = true,
        conflicts_with_all = ["changed", "newer_than"]
    )]
    pub older_than: Option<String>,

    #[arg(long = "hash", requires = "json")]
    pub hash: bool,

    #[arg(long = "hash-algo", value_enum, value_name = "ALGO")]
    pub hash_algo: Option<HashAlgorithm>,

    #[arg(long = "owner", value_name = "USER", value_delimiter = ',')]
    pub owner: Vec<String>,

    #[arg(long = "hash-max-size", value_name = "SIZE", requires = "hash")]
    pub hash_max_size: Option<String>,

    #[arg(long = "empty")]
    pub empty: bool,

    #[arg(
        short = 'E',
        long = "exclude",
        value_name = "PATTERN",
        value_parser = clap::builder::NonEmptyStringValueParser::new()
    )]
    pub exclude: Vec<String>,

    #[arg(long = "one-file-system", alias = "xdev")]
    pub one_file_system: bool,

    #[arg(long = "no-ignore")]
    pub no_ignore: bool,

    #[arg(long = "no-smart-ignore")]
    pub no_smart_ignore: bool,

    #[arg(long = "ignore-file", value_name = "PATH")]
    pub ignore_file: Vec<PathBuf>,

    #[arg(long = "color", value_enum, default_value = "auto")]
    pub color: ColorMode,

    #[arg(short = 'l', long = "long", conflicts_with = "json")]
    pub long: bool,

    #[arg(short = 'z', long = "fuzzy")]
    pub fuzzy: bool,

    #[arg(long = "stream", conflicts_with_all = ["sort", "tree", "exec_batch"])]
    pub stream: bool,

    #[arg(long = "summary")]
    pub summary: bool,

    #[arg(long = "lines")]
    pub lines: bool,

    #[arg(long = "sort", value_enum, value_name = "CRITERIA")]
    pub sort: Option<SortBy>,

    #[arg(short = 'R', long = "reverse")]
    pub reverse: bool,

    #[arg(long = "limit", value_name = "NUM")]
    pub limit: Option<usize>,

    #[arg(short = 's', long = "case-sensitive")]
    pub case_sensitive: bool,

    #[arg(short = 'x', long = "exact")]
    pub exact: bool,

    #[arg(short = 'g', long = "glob")]
    pub glob: bool,

    #[arg(short = 'r', long = "regex")]
    pub regex: bool,

    #[arg(short = 'H', long = "hidden")]
    pub hidden: bool,

    #[arg(short = 'p', long = "full-path")]
    pub full_path: bool,

    #[arg(short = 'a', long = "absolute-path")]
    pub absolute_path: bool,

    #[arg(short = 'L', long = "follow")]
    pub follow: bool,

    #[arg(long = "json")]
    pub json: bool,

    #[arg(long = "min-depth", value_name = "NUM")]
    pub min_depth: Option<usize>,

    #[arg(short = 'm', long = "max-depth", value_name = "NUM")]
    pub max_depth: Option<usize>,

    #[arg(short = 'j', long = "threads", value_name = "NUM")]
    pub threads: Option<usize>,

    #[arg(short = '0', long = "print0")]
    pub print0: bool,

    #[arg(long = "time")]
    pub time: bool,

    #[arg(
        long = "tree",
        conflicts_with_all = ["json", "long", "print0", "exec", "exec_batch", "files_from"]
    )]
    pub tree: bool,

    #[arg(
        short = 'X',
        long = "exec",
        num_args = 1..,
        value_name = "CMD",
        allow_hyphen_values = true,
        conflicts_with_all = ["json", "long", "print0", "lines"]
    )]
    pub exec: Option<Vec<String>>,

    #[arg(
        long = "exec-batch",
        num_args = 1..,
        value_name = "CMD",
        allow_hyphen_values = true,
        conflicts_with_all = ["exec", "json", "long", "print0", "lines"]
    )]
    pub exec_batch: Option<Vec<String>>,

    #[arg(long = "generate-completions", value_enum, value_name = "SHELL")]
    pub generate_completions: Option<clap_complete::Shell>,
}

impl Cli {
    pub fn normalize(&mut self) {
        // A bare word is always the pattern, even if a directory with that
        // name exists. Paths are explicit: `.`, `..`, `/`, or anything with a
        // separator. This keeps behavior stable across repositories.
        if self.files_from.is_none() {
            if self.path.is_none() {
                let pattern_is_path = self
                    .pattern
                    .as_deref()
                    .is_some_and(|p| p == "." || p == ".." || p == "/" || p.contains('/'));
                if pattern_is_path {
                    self.path = self.pattern.take().map(PathBuf::from);
                } else {
                    self.path = Some(PathBuf::from("."));
                }
            }
            if self.absolute_path
                && let Some(path) = &self.path
                && let Ok(abs) = std::path::absolute(path)
            {
                self.path = Some(abs);
            }
        }
        if self.fuzzy && self.sort.is_none() && !self.stream {
            self.sort = Some(SortBy::Score);
        }
    }
}
