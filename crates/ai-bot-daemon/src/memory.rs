use std::fs;
use std::path::{Path, PathBuf};

use ai_bot_protocol::{
    MemoryBounds, MemoryOverview, MemoryTopicContent, MemoryTopicSummary, ProtocolError,
};

/// Concrete local-filesystem module reading/validating ai-bot's two-tier Markdown Memory
/// (`<root>/core.md` + `<root>/topics/<slug>.md`, ADR-0005).
#[derive(Clone, Debug)]
pub struct MemoryStore {
    root_dir: PathBuf,
    bounds: MemoryBounds,
}

impl MemoryStore {
    pub fn new(root_dir: impl Into<PathBuf>, bounds: MemoryBounds) -> Self {
        Self {
            root_dir: root_dir.into(),
            bounds,
        }
    }

    pub fn from_env(root_dir: impl Into<PathBuf>) -> Self {
        let defaults = MemoryBounds::default();
        let bounds = MemoryBounds {
            max_core_lines: parse_env_u32("AI_BOT_CORE_MEMORY_MAX_LINES", defaults.max_core_lines),
            max_core_bytes: parse_env_u64("AI_BOT_CORE_MEMORY_MAX_BYTES", defaults.max_core_bytes),
            max_topic_bytes: parse_env_u64(
                "AI_BOT_TOPIC_MEMORY_MAX_BYTES",
                defaults.max_topic_bytes,
            ),
            max_topics: parse_env_u32("AI_BOT_MAX_MEMORY_TOPICS", defaults.max_topics),
        };
        Self::new(root_dir, bounds)
    }

    pub fn root_dir(&self) -> &Path {
        &self.root_dir
    }

    pub fn bounds(&self) -> MemoryBounds {
        self.bounds
    }

    pub fn core_path(&self) -> PathBuf {
        self.root_dir.join("core.md")
    }

    pub fn topics_dir(&self) -> PathBuf {
        self.root_dir.join("topics")
    }

    /// Reads `memory/core.md` and indexes `memory/topics/*.md` without loading full topic bodies.
    pub fn overview(&self) -> Result<MemoryOverview, ProtocolError> {
        let core_content = match fs::read_to_string(self.core_path()) {
            Ok(s) => s,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(err) => {
                return Err(ProtocolError::Internal {
                    reason: format!("read memory/core.md: {err}"),
                });
            }
        };
        let core_lines = count_lines(&core_content);
        let core_bytes = core_content.len() as u64;

        let mut topics = Vec::new();
        let topics_dir = self.topics_dir();
        if topics_dir.is_dir() {
            let entries = fs::read_dir(&topics_dir).map_err(|err| ProtocolError::Internal {
                reason: format!("read memory/topics dir: {err}"),
            })?;
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.is_file() {
                    continue;
                }
                let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                let Some(slug) = file_name.strip_suffix(".md") else {
                    continue;
                };
                if !is_valid_topic_slug(slug) {
                    continue;
                }
                if let Ok(content) = fs::read_to_string(&path) {
                    topics.push(MemoryTopicSummary {
                        slug: slug.to_owned(),
                        title: extract_markdown_title(slug, &content),
                        lines: count_lines(&content),
                        bytes: content.len() as u64,
                    });
                }
            }
        }
        topics.sort_by(|a, b| a.slug.cmp(&b.slug));

        Ok(MemoryOverview {
            core_content,
            core_lines,
            core_bytes,
            bounds: self.bounds,
            topics,
        })
    }

    /// Reads a single validated topic file (`memory/topics/<slug>.md`).
    pub fn read_topic(&self, raw_slug: &str) -> Result<MemoryTopicContent, ProtocolError> {
        let slug = raw_slug.trim().to_ascii_lowercase();
        if !is_valid_topic_slug(&slug) {
            return Err(ProtocolError::InvalidCommand {
                reason: format!("invalid memory topic slug '{raw_slug}'"),
            });
        }
        let path = self.topics_dir().join(format!("{slug}.md"));
        let content = match fs::read_to_string(&path) {
            Ok(s) => s,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Err(ProtocolError::MemoryTopicNotFound { slug });
            }
            Err(err) => {
                return Err(ProtocolError::Internal {
                    reason: format!("read memory topic '{slug}': {err}"),
                });
            }
        };
        let title = extract_markdown_title(&slug, &content);
        let lines = count_lines(&content);
        let bytes = content.len() as u64;
        Ok(MemoryTopicContent {
            slug,
            title,
            content,
            lines,
            bytes,
        })
    }
}

pub fn is_valid_topic_slug(slug: &str) -> bool {
    let bytes = slug.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 {
        return false;
    }
    if !(bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit()) {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(*b, b'-' | b'_'))
}

fn count_lines(content: &str) -> u32 {
    if content.is_empty() {
        return 0;
    }
    let trimmed = content.strip_suffix('\n').unwrap_or(content);
    if trimmed.is_empty() {
        return 0;
    }
    trimmed.split('\n').count() as u32
}

fn extract_markdown_title(slug: &str, content: &str) -> String {
    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix('#') {
            let heading = rest.trim_start_matches('#').trim();
            if !heading.is_empty() {
                return heading.to_owned();
            }
        }
        let mut chars = line.chars();
        let prefix: String = chars.by_ref().take(77).collect();
        return if chars.next().is_some() {
            format!("{prefix}...")
        } else {
            prefix
        };
    }
    slug.to_owned()
}

fn parse_env_u32(name: &str, fallback: u32) -> u32 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(fallback)
}

fn parse_env_u64(name: &str, fallback: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(fallback)
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn memory_store_reads_core_and_topics_and_rejects_traversal() {
        let tmp = TempDir::new().expect("tempdir");
        let store = MemoryStore::new(tmp.path(), MemoryBounds::default());

        let empty = store.overview().expect("empty overview");
        assert!(empty.core_content.is_empty());
        assert_eq!(empty.core_lines, 0);
        assert!(empty.topics.is_empty());

        fs::write(tmp.path().join("core.md"), "# Core\n- Theme: bamboo\n").expect("write core");
        fs::create_dir_all(tmp.path().join("topics")).expect("mkdir topics");
        fs::write(
            tmp.path().join("topics/homelab.md"),
            "# Homelab\nTailscale + Podman\n",
        )
        .expect("write topic");

        let overview = store.overview().expect("overview");
        assert_eq!(overview.core_lines, 2);
        assert_eq!(overview.topics.len(), 1);
        assert_eq!(overview.topics[0].slug, "homelab");
        assert_eq!(overview.topics[0].title, "Homelab");

        let topic = store.read_topic("homelab").expect("read topic");
        assert!(topic.content.contains("Tailscale"));

        let err = store.read_topic("../core").expect_err("reject traversal");
        assert!(matches!(err, ProtocolError::InvalidCommand { .. }));

        let missing = store.read_topic("unknown").expect_err("missing topic");
        assert!(matches!(missing, ProtocolError::MemoryTopicNotFound { .. }));
    }
}
