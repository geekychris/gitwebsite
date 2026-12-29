//! AsciiDoc → HTML via Asciidoctor.
//!
//! Asciidoctor is Ruby; starting it per file costs ~0.3 s, so a build renders every changed
//! document in one Ruby process (documents in, JSON out) and caches the HTML by a hash of
//! the source and attributes in `.gw-cache/render/`.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const SCRIPT: &str = r#"
require 'json'
begin
  require 'asciidoctor'
rescue LoadError
  STDERR.puts 'asciidoctor gem not found: gem install asciidoctor'
  exit 3
end
jobs = JSON.parse(STDIN.read)
out = {}
jobs.each do |j|
  attrs = { 'showtitle!' => '', 'icons' => 'font', 'source-highlighter' => 'highlight.js',
            'sectanchors' => '', 'idprefix' => '', 'idseparator' => '-', 'experimental' => '' }.merge(j['attrs'] || {})
  begin
    out[j['id']] = Asciidoctor.convert(j['text'], safe: :safe, standalone: false,
                                       base_dir: j['base_dir'], attributes: attrs)
  rescue => e
    out[j['id']] = { 'error' => e.message }
  end
end
STDOUT.write(JSON.generate(out))
"#;

#[derive(Serialize)]
struct Job<'a> {
    id: &'a str,
    text: &'a str,
    base_dir: String,
    attrs: &'a BTreeMap<String, String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Out {
    Html(String),
    Err { error: String },
}

pub struct Doc {
    pub id: String,
    pub text: String,
    pub base_dir: PathBuf,
    pub attrs: BTreeMap<String, String>,
}

pub struct Renderer {
    pub ruby: String,
    pub cache_dir: PathBuf,
}

impl Renderer {
    fn key(d: &Doc) -> String {
        let mut h = Sha256::new();
        h.update(b"gw-render-v1");
        h.update(d.text.as_bytes());
        for (k, v) in &d.attrs {
            h.update(k.as_bytes());
            h.update(b"=");
            h.update(v.as_bytes());
        }
        hex::encode(&h.finalize()[..12])
    }

    /// Render many documents; returns id → HTML. Uses the cache where it can.
    pub fn render_all(&self, docs: &[Doc]) -> Result<BTreeMap<String, String>> {
        std::fs::create_dir_all(&self.cache_dir)?;
        let mut out = BTreeMap::new();
        let mut todo = vec![];
        for d in docs {
            let f = self.cache_dir.join(format!("{}.html", Self::key(d)));
            match std::fs::read_to_string(&f) {
                Ok(html) => {
                    out.insert(d.id.clone(), html);
                }
                Err(_) => todo.push(d),
            }
        }
        if todo.is_empty() {
            return Ok(out);
        }
        let jobs: Vec<Job> = todo
            .iter()
            .map(|d| Job { id: &d.id, text: &d.text, base_dir: d.base_dir.display().to_string(), attrs: &d.attrs })
            .collect();
        let input = serde_json::to_string(&jobs)?;
        let mut child = Command::new(&self.ruby)
            // UTF-8 whatever the locale: an app started from Finder has no LANG, and Ruby would
            // read the JSON on stdin as US-ASCII and fail on the first non-ASCII character.
            .args(["-E", "UTF-8:UTF-8", "-e", SCRIPT])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("starting {} (Ruby with the asciidoctor gem is required)", self.ruby))?;
        // Ruby may exit before reading its input (no asciidoctor gem): wait for it whatever
        // the write did, so it is reaped and its own error is the one reported.
        let wrote = child.stdin.take().unwrap().write_all(input.as_bytes());
        let res = child.wait_with_output()?;
        if !res.status.success() {
            bail!("asciidoctor failed: {}", String::from_utf8_lossy(&res.stderr));
        }
        wrote.context("writing to asciidoctor")?;
        let rendered: BTreeMap<String, Out> = serde_json::from_slice(&res.stdout).context("reading asciidoctor output")?;
        let mut errors = vec![];
        for d in todo {
            match rendered.get(&d.id) {
                Some(Out::Html(h)) => {
                    std::fs::write(self.cache_dir.join(format!("{}.html", Self::key(d))), h)?;
                    out.insert(d.id.clone(), h.clone());
                }
                Some(Out::Err { error }) => errors.push(format!("{}: {error}", d.id)),
                None => errors.push(format!("{}: not rendered", d.id)),
            }
        }
        if !errors.is_empty() {
            bail!("rendering failed:\n  {}", errors.join("\n  "));
        }
        Ok(out)
    }
}

pub fn render_one(ruby: &str, cache: &Path, doc: Doc) -> Result<String> {
    let id = doc.id.clone();
    let r = Renderer { ruby: ruby.into(), cache_dir: cache.into() };
    Ok(r.render_all(&[doc])?.remove(&id).unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A Ruby that exits before reading its input (as the system Ruby does without the
    /// asciidoctor gem): the renderer reports its error rather than the broken pipe, which
    /// means it waited for the process instead of leaving a zombie.
    #[test]
    fn ruby_exiting_early_is_waited_for() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("gw-render-early-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let ruby = dir.join("ruby");
        std::fs::write(&ruby, "#!/bin/sh\necho 'asciidoctor gem not found' >&2\nexit 3\n").unwrap();
        std::fs::set_permissions(&ruby, std::fs::Permissions::from_mode(0o755)).unwrap();
        // Far more than a pipe holds, so the write fails once the process has gone.
        let doc = Doc { id: "big".into(), text: "x".repeat(1 << 20), base_dir: dir.clone(), attrs: BTreeMap::new() };
        let err = render_one(ruby.to_str().unwrap(), &dir.join("cache"), doc).unwrap_err();
        assert!(format!("{err:#}").contains("asciidoctor gem not found"), "{err:#}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
