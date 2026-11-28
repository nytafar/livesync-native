//! `lsync conflicts`: list, show and resolve a vault's open conflicts on the
//! server (spec D9, issue #7), and keep a log of every resolution.
//!
//! Every subcommand works on the vault's database, never on its folder: a
//! vault the service (or a daemon) runs takes the result from the changes
//! feed, one synced now and then at its next pull, and one lsync does not
//! run here (disabled, or synced on this machine by the plugin) is never
//! touched locally. Each write names the revision it replaces, so a client
//! that writes the same document meanwhile makes the write fail (reported,
//! nothing lost), never overwrites a side.
//!
//! The log is `conflicts.jsonl` in the vault's state folder: one JSON object
//! per line, appended under a file lock, never rewritten.

use crate::config::{self, FileConfig, Selected};
use crate::route;
use anyhow::{anyhow, bail, Context, Result};
use livesync_engine::conflicts::{self as cx, Applied, AutoPlan, Conflict, Keep, Leaf, Remote, Resolution};
use livesync_engine::{EngineError, Index, State};
use livesync_host::config::{Dirs, Mode};
use livesync_host::protocol::method;
use livesync_remote::Couch;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

/// Some item stays open, changed meanwhile or was refused.
pub const EXIT_UNRESOLVED: u8 = 3;

#[derive(clap::Subcommand, Debug)]
pub enum ConflictsCmd {
    /// Every open conflict: its leaves (revision, mtime, size, deleted),
    /// whether the sides share a base, and what the automatic rules would do
    List {
        #[arg(long)]
        json: bool,
    },
    /// One conflict: base, winner and losers, and a merge of the winner
    /// with each loser with conflict markers around only the overlapping hunks
    Show {
        /// The file's vault-relative path
        path: String,
        #[arg(long)]
        json: bool,
    },
    /// Resolve conflicts on the server: keep a leaf, store merged content,
    /// apply the automatic rules, or a plan. Exit 0 when every conflict
    /// named is resolved (or was not in conflict), 3 when some stay open
    Resolve(ResolveArgs),
    /// The resolutions recorded for this vault on this machine
    History {
        #[arg(long)]
        json: bool,
    },
    /// Bring back a leaf a recorded resolution removed, as the current
    /// content (the document must not be in conflict again)
    Undo {
        /// The resolution's id (see `lsync conflicts history`)
        id: u64,
        /// The removed leaf to bring back, where the resolution removed several
        #[arg(long, value_name = "REV")]
        rev: Option<String>,
        /// Say what would be done; write nothing
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        json: bool,
    },
}

#[derive(clap::Args, Debug)]
#[command(group(clap::ArgGroup::new("how").required(true).args(["keep", "content_file", "auto", "plan"])))]
pub struct ResolveArgs {
    /// Vault-relative paths (one for --keep and --content-file; none for
    /// --auto means every open conflict)
    pub paths: Vec<String>,
    /// Keep this leaf's content and remove every other leaf: a revision
    /// (or a unique prefix of one), `local` (the leaf this machine's index
    /// has the file at) or `remote` (the other leaf, where there are two)
    #[arg(long, value_name = "REV|local|remote")]
    pub keep: Option<String>,
    /// Store this file's bytes as the content and remove every other leaf
    #[arg(long, value_name = "FILE")]
    pub content_file: Option<PathBuf>,
    /// Apply only what the automatic rules resolve; report the rest as open
    #[arg(long)]
    pub auto: bool,
    /// A JSON plan of resolutions, applied in order (see the README)
    #[arg(long, value_name = "FILE")]
    pub plan: Option<PathBuf>,
    /// Decide and report; write nothing
    #[arg(long)]
    pub dry_run: bool,
    #[arg(long)]
    pub json: bool,
}

/// The vault being worked on, and how lsync runs it here.
struct Ctx {
    vault: String,
    database: String,
    remote: Remote,
    /// Where the log is, and the index if lsync keeps one for the vault here.
    state_dir: PathBuf,
    folder: PathBuf,
    index: Option<Index>,
    /// The service's name for the vault, when the service runs it.
    served: Option<String>,
    two_way: bool,
    scope: livesync_model::scope::Scope,
}

impl Ctx {
    fn runs_here(&self) -> &'static str {
        if self.served.is_some() {
            "the lsync service runs this vault: it takes the result from the changes feed"
        } else if self.index.is_some() {
            "lsync syncs this vault here: its next pull brings the result into the folder"
        } else {
            "lsync does not sync this vault here: only the server was changed, and the clients that sync it take the result from there"
        }
    }

    fn header(&self) -> Value {
        json!({
            "vault": self.vault,
            "database": self.database,
            "served": self.served.is_some(),
            "index": self.index.is_some(),
            "locked": self.remote.locked,
        })
    }
}

fn open(rt: &tokio::runtime::Runtime, sel: &Selected, cfg: &FileConfig, dirs: &Dirs) -> Result<Ctx> {
    let r = config::resolve(sel, cfg, dirs, true)?;
    // Whether the service runs the vault: only for what this command says
    // and which state folder it uses. A service that cannot be asked
    // changes nothing here: the folder is never written either way.
    let served = match route::connect(&[method::STATUS]) {
        Ok(Some(mut c)) => match route::status_of(&mut c, None) {
            Ok(st) => {
                route::find(&st, &r).map(|v| (v.name.clone(), v.settings.as_ref().map(|s| PathBuf::from(&s.state_dir))))
            }
            Err(e) => {
                tracing::warn!("cannot ask the lsync service which vaults it runs ({e:#})");
                None
            }
        },
        Ok(None) => None,
        Err(e) => {
            tracing::warn!("cannot ask the lsync service which vaults it runs ({e:#})");
            None
        }
    };
    let state_dir = served
        .as_ref()
        .and_then(|(_, s)| s.clone())
        .unwrap_or_else(|| r.state_dir.clone());
    let couch = Couch::new(&r.remote)?;
    let label = couch.label().to_string();
    let index_path = state_dir.join("index.sqlite");
    let index = if index_path.exists() {
        let ix = Index::open_read_only(&index_path)
            .with_context(|| format!("reading the index {}", index_path.display()))?;
        match ix.get_meta("remote")? {
            Some(l) if l != label => {
                tracing::warn!(
                    "the index {} is for another database ({l}); it is not used",
                    index_path.display()
                );
                None
            }
            _ => Some(ix),
        }
    } else {
        None
    };
    let remote = match rt.block_on(Remote::open(couch, r.passphrase.clone(), r.accept_unencrypted_content)) {
        Ok(rm) => rm,
        Err(EngineError::Refused(f)) => return Err(anyhow!(Refused(f.to_string()))),
        Err(e) => return Err(e.into()),
    };
    Ok(Ctx {
        vault: sel.name.clone(),
        database: r.remote.database.clone(),
        remote,
        state_dir,
        folder: r.vault.clone(),
        index,
        served: served.map(|s| s.0),
        two_way: sel.mode != Mode::PullOnly,
        scope: r.scope.clone(),
    })
}

/// A gate's refusal: exit 2, as for the other commands.
#[derive(Debug)]
struct Refused(String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "refused: {}", self.0)
    }
}

impl std::error::Error for Refused {}

pub fn run(sel: &Selected, cfg: &FileConfig, dirs: &Dirs, cmd: ConflictsCmd) -> Result<u8> {
    if let ConflictsCmd::History { json } = &cmd {
        // The log only: no server needed.
        let r = config::resolve(sel, cfg, dirs, false)?;
        return history(&Log::new(&r.state_dir), *json);
    }
    if let ConflictsCmd::Resolve(a) = &cmd {
        check_args(a)?;
    }
    let rt = crate::rt()?;
    let ctx = match open(&rt, sel, cfg, dirs) {
        Ok(c) => c,
        Err(e) if e.downcast_ref::<Refused>().is_some() => {
            eprintln!("conflicts: {e}");
            return Ok(2);
        }
        Err(e) => return Err(e),
    };
    match cmd {
        ConflictsCmd::List { json } => rt.block_on(list(&ctx, json)),
        ConflictsCmd::Show { path, json } => rt.block_on(show(&ctx, &path, json)),
        ConflictsCmd::Resolve(a) => rt.block_on(resolve(&ctx, a)),
        ConflictsCmd::Undo { id, rev, dry_run, json } => rt.block_on(undo(&ctx, id, rev, dry_run, json)),
        ConflictsCmd::History { .. } => unreachable!("handled above"),
    }
}

fn check_args(a: &ResolveArgs) -> Result<()> {
    if (a.keep.is_some() || a.content_file.is_some()) && a.paths.len() != 1 {
        bail!("--keep and --content-file resolve one file: give exactly one path");
    }
    if a.plan.is_some() && !a.paths.is_empty() {
        bail!("--plan names its files itself: give no paths with it");
    }
    if let Some(k) = &a.keep {
        if k == "both" {
            bail!("--keep both is not offered: lsync conflicts works on the server and writes no conflict copies into the vault. Keep one leaf, and carry the other's text over with --content-file");
        }
        if k.is_empty() {
            bail!("--keep needs a revision, `local` or `remote`");
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Output shapes

fn utc(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Civil date from days since 1970-01-01 (H. Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

fn leaf_json(l: &Leaf, winner: bool) -> Value {
    json!({
        "rev": l.rev,
        "winner": winner,
        "path": l.path,
        "mtime": l.mtime,
        "size": l.size,
        "deleted": l.deleted,
        "type": match l.kind { livesync_model::FileKind::Plain => "plain", livesync_model::FileKind::Binary => "newnote" },
        "hash": l.hash(),
        "error": l.content.as_ref().err(),
    })
}

fn base_json(c: &Conflict, loser: &str) -> Value {
    match c.base_of(loser) {
        Some(b) => json!({"rev": b.rev, "mtime": b.mtime, "size": b.size, "deleted": b.deleted, "source": b.source}),
        None => Value::Null,
    }
}

fn auto_json(p: &AutoPlan) -> Value {
    json!({
        "outcome": p.outcome,
        "rule": p.rule,
        "keep_rev": p.keep_rev,
        "reason": p.reason,
        "detail": p.detail,
        "pairs": p.pairs,
    })
}

fn conflict_json(c: &Conflict, p: &AutoPlan) -> Value {
    let first = &c.losers[0].rev;
    json!({
        "path": c.path,
        "id": c.id,
        "leaves": c.leaves().map(|l| leaf_json(l, l.rev == c.winner.rev)).collect::<Vec<_>>(),
        "has_base": c.base_of(first).is_some(),
        "base": base_json(c, first),
        "auto": auto_json(p),
    })
}

fn auto_text(p: &AutoPlan) -> String {
    match p.outcome {
        "identical" => "identical: keeps the winner, removes the rest".into(),
        "keep" => format!("keep {} ({})", p.keep_rev.as_deref().unwrap_or("?"), p.rule),
        "merged" => format!("merged ({})", p.rule),
        _ => format!(
            "open: {}{}",
            p.reason.as_deref().unwrap_or("open"),
            p.detail.as_deref().map(|d| format!(" ({d})")).unwrap_or_default()
        ),
    }
}

fn size(b: u64) -> String {
    format!("{b} B")
}

// ---------------------------------------------------------------------------
// list, show

/// Every open conflict, and the documents that could not be read (with why).
async fn read_all(ctx: &Ctx) -> Result<(Vec<Conflict>, Vec<(String, String)>)> {
    let mut out = Vec::new();
    let mut failed = Vec::new();
    for (id, path) in ctx.remote.conflicted(&ctx.scope).await? {
        match ctx.remote.read(&id, ctx.index.as_ref()).await {
            Ok(Some(c)) => out.push(c),
            Ok(None) => {}
            Err(e) => failed.push((path, e.to_string())),
        }
    }
    Ok((out, failed))
}

async fn list(ctx: &Ctx, json: bool) -> Result<u8> {
    let settings = cx::settings();
    let (all, failed) = read_all(ctx).await?;
    let plans: Vec<AutoPlan> = all.iter().map(|c| cx::auto_plan(c, &settings)).collect();
    let resolvable = plans.iter().filter(|p| p.outcome != "open").count();
    if json {
        let mut v = ctx.header();
        v["conflicts"] = all.iter().zip(&plans).map(|(c, p)| conflict_json(c, p)).collect();
        v["unreadable"] = failed.iter().map(|(p, e)| json!({"path": p, "error": e})).collect();
        v["summary"] = json!({"open": all.len(), "auto_resolvable": resolvable, "stay_open": all.len() - resolvable, "unreadable": failed.len()});
        println!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(0);
    }
    for (p, e) in &failed {
        eprintln!("{p}: in conflict, but cannot be read: {e}");
    }
    if all.is_empty() {
        println!("no open conflicts in vault {} (database {})", ctx.vault, ctx.database);
        return Ok(0);
    }
    println!(
        "{} open conflict(s) in vault {} (database {}):",
        all.len(),
        ctx.vault,
        ctx.database
    );
    for (c, p) in all.iter().zip(&plans) {
        println!(
            "{}  [{} leaves, {}]  {}",
            c.path,
            c.losers.len() + 1,
            if c.base_of(&c.losers[0].rev).is_some() {
                "base"
            } else {
                "no base"
            },
            auto_text(p)
        );
        for l in c.leaves() {
            println!(
                "    {:<40} {:<6} {}  {:>10}{}",
                l.rev,
                if l.rev == c.winner.rev { "winner" } else { "" },
                utc(l.mtime),
                size(l.size),
                if l.deleted { "  deleted" } else { "" }
            );
        }
    }
    println!(
        "{resolvable} resolve automatically (`lsync conflicts resolve --auto`), {} need a person",
        all.len() - resolvable
    );
    Ok(0)
}

async fn show(ctx: &Ctx, path: &str, json: bool) -> Result<u8> {
    let Some(c) = ctx.remote.read_path(path, ctx.index.as_ref()).await? else {
        bail!("{path} has no open conflict");
    };
    let settings = cx::settings();
    let plan = cx::auto_plan(&c, &settings);
    let kind = settings.kind_of(&c.path);
    let mut views = Vec::new();
    for l in &c.losers {
        let base = c.base_of(&l.rev);
        let (Ok(wc), Ok(lc)) = (&c.winner.content, &l.content) else {
            views.push(json!({"left": c.winner.rev, "right": l.rev, "base": base.map(|b| &b.rev), "text": null, "conflicts": null}));
            continue;
        };
        let input = livesync_merge::Input {
            base: base.map(|b| livesync_merge::Version {
                content: &b.content,
                mtime: b.mtime,
                deleted: b.deleted,
            }),
            ours: livesync_merge::Version {
                content: wc,
                mtime: c.winner.mtime,
                deleted: c.winner.deleted,
            },
            theirs: livesync_merge::Version {
                content: lc,
                mtime: l.mtime,
                deleted: l.deleted,
            },
        };
        let (ours, theirs) = (format!("winner {}", c.winner.rev), l.rev.clone());
        let base_label = base.map_or("base (none)".to_string(), |b| format!("base {}", b.rev));
        let labels = livesync_merge::Labels {
            ours: &ours,
            base: &base_label,
            theirs: &theirs,
        };
        let m = livesync_merge::merge3(kind, &input, &settings, &labels);
        views.push(json!({
            "left": c.winner.rev,
            "right": l.rev,
            "base": base.map(|b| &b.rev),
            "text": m.as_ref().map(|m| &m.text),
            "conflicts": m.as_ref().map(|m| m.conflicts),
        }));
    }
    if json {
        let mut v = ctx.header();
        v["path"] = json!(c.path);
        v["id"] = json!(c.id);
        v["base"] = base_json(&c, &c.losers[0].rev);
        v["winner"] = leaf_json(&c.winner, true);
        v["losers"] = c.losers.iter().map(|l| leaf_json(l, false)).collect();
        v["auto"] = auto_json(&plan);
        v["merge3"] = Value::Array(views);
        println!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(0);
    }
    println!("{} ({})", c.path, c.id);
    let line = |what: &str, l: &Leaf| {
        println!(
            "  {what:<7} {:<40} {}  {:>10}{}{}",
            l.rev,
            utc(l.mtime),
            size(l.size),
            if l.deleted { "  deleted" } else { "" },
            l.content
                .as_ref()
                .err()
                .map(|e| format!("  unreadable: {e}"))
                .unwrap_or_default()
        );
    };
    match c.base_of(&c.losers[0].rev) {
        Some(b) => println!(
            "  base    {:<40} {}  {:>10}  (from the {})",
            b.rev,
            utc(b.mtime),
            size(b.size),
            b.source
        ),
        None => println!("  base    none (no common ancestor the server or this machine still has)"),
    }
    line("winner", &c.winner);
    for l in &c.losers {
        line("loser", l);
    }
    println!("  auto    {}", auto_text(&plan));
    for v in &views {
        println!();
        match v["text"].as_str() {
            Some(t) => {
                println!(
                    "--- merge of {} and {} ({} conflicting hunk(s)):",
                    v["left"].as_str().unwrap_or_default(),
                    v["right"].as_str().unwrap_or_default(),
                    v["conflicts"]
                );
                print!("{t}");
                if !t.ends_with('\n') && !t.is_empty() {
                    println!();
                }
            }
            None => println!(
                "--- no text view of {} and {} (binary, deleted or unreadable)",
                v["left"].as_str().unwrap_or_default(),
                v["right"].as_str().unwrap_or_default()
            ),
        }
    }
    Ok(0)
}

// ---------------------------------------------------------------------------
// resolve

/// One thing to resolve.
#[derive(Debug, Clone)]
enum How {
    Auto,
    Keep(String),
    Content { bytes: Vec<u8>, from: String },
}

impl How {
    fn name(&self) -> &'static str {
        match self {
            How::Auto => "auto",
            How::Keep(_) => "keep",
            How::Content { .. } => "content",
        }
    }
}

#[derive(Debug, Clone)]
struct Item {
    path: String,
    how: How,
    /// The live leaves the plan was made against: anything else now is a
    /// change, and the item is skipped.
    leaves: Option<Vec<String>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PlanFile {
    /// The vault the plan is for; refused for another.
    #[serde(default)]
    vault: Option<String>,
    resolutions: Vec<PlanItem>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PlanItem {
    path: String,
    #[serde(default)]
    keep: Option<String>,
    #[serde(default)]
    content_file: Option<PathBuf>,
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    auto: bool,
    #[serde(default)]
    leaves: Option<Vec<String>>,
    /// Free text for the people reading the plan; ignored.
    #[serde(default)]
    #[allow(dead_code)]
    note: Option<String>,
}

fn read_plan(path: &Path, vault: &str) -> Result<Vec<Item>> {
    let text = std::fs::read_to_string(path).with_context(|| format!("reading the plan {}", path.display()))?;
    let plan: PlanFile =
        serde_json::from_str(&text).with_context(|| format!("the plan {} is not a valid plan", path.display()))?;
    if let Some(v) = plan.vault.as_deref().filter(|v| *v != vault) {
        bail!("the plan {} is for vault {v}, not {vault}", path.display());
    }
    let dir = path.parent().unwrap_or(Path::new("."));
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for (i, p) in plan.resolutions.into_iter().enumerate() {
        let n = i + 1;
        let given = [p.keep.is_some(), p.content_file.is_some(), p.content.is_some(), p.auto]
            .iter()
            .filter(|b| **b)
            .count();
        if given != 1 {
            bail!(
                "plan entry {n} ({}): give exactly one of keep, content_file, content or auto",
                p.path
            );
        }
        if !seen.insert(p.path.clone()) {
            bail!("plan entry {n}: {} is in the plan twice", p.path);
        }
        let how = if let Some(k) = p.keep {
            if k == "both" || k.is_empty() {
                bail!(
                    "plan entry {n} ({}): keep needs a revision, `local` or `remote`",
                    p.path
                );
            }
            How::Keep(k)
        } else if let Some(f) = p.content_file {
            let f = if f.is_absolute() { f } else { dir.join(f) };
            let bytes = std::fs::read(&f).with_context(|| format!("plan entry {n}: reading {}", f.display()))?;
            How::Content {
                bytes,
                from: f.display().to_string(),
            }
        } else if let Some(c) = p.content {
            How::Content {
                bytes: c.into_bytes(),
                from: "plan".into(),
            }
        } else {
            How::Auto
        };
        out.push(Item {
            path: clean_path(&p.path),
            how,
            leaves: p.leaves,
        });
    }
    Ok(out)
}

fn clean_path(p: &str) -> String {
    p.trim_start_matches("./").to_string()
}

/// The outcome of one item.
#[derive(Debug, Serialize)]
struct ItemResult {
    path: String,
    id: Option<String>,
    /// `resolved`, `would_resolve` (dry run), `open` (the rules leave it to
    /// a person; what came before the open pair is applied),
    /// `not_conflicted`, `changed` (the document is not as the plan or the
    /// read saw it; nothing or not everything was written), `refused`,
    /// `failed` (an error; `detail` says which).
    status: &'static str,
    how: &'static str,
    rule: Option<String>,
    /// `winner`, `leaf` or `content`.
    keep: Option<&'static str>,
    kept_rev: Option<String>,
    writes_content: bool,
    written_rev: Option<String>,
    /// Removed leaves (in a dry run: the ones it would remove).
    removed: Vec<String>,
    not_removed: Vec<Value>,
    /// Leaves still live besides the winner afterwards.
    remaining: Vec<String>,
    content_hash: Option<String>,
    reason: Option<String>,
    detail: Option<String>,
    log_id: Option<u64>,
}

impl ItemResult {
    fn new(path: &str, how: &How) -> Self {
        ItemResult {
            path: path.to_string(),
            id: None,
            status: "refused",
            how: how.name(),
            rule: None,
            keep: None,
            kept_rev: None,
            writes_content: false,
            written_rev: None,
            removed: vec![],
            not_removed: vec![],
            remaining: vec![],
            content_hash: None,
            reason: None,
            detail: None,
            log_id: None,
        }
    }

    fn ok(&self) -> bool {
        matches!(self.status, "resolved" | "would_resolve" | "not_conflicted")
    }
}

async fn resolve(ctx: &Ctx, a: ResolveArgs) -> Result<u8> {
    let items: Vec<Item> = if let Some(p) = &a.plan {
        read_plan(p, &ctx.vault)?
    } else if let Some(k) = &a.keep {
        vec![Item {
            path: clean_path(&a.paths[0]),
            how: How::Keep(k.clone()),
            leaves: None,
        }]
    } else if let Some(f) = &a.content_file {
        let bytes = std::fs::read(f).with_context(|| format!("reading {}", f.display()))?;
        vec![Item {
            path: clean_path(&a.paths[0]),
            how: How::Content {
                bytes,
                from: f.display().to_string(),
            },
            leaves: None,
        }]
    } else if a.paths.is_empty() {
        ctx.remote
            .conflicted(&ctx.scope)
            .await?
            .into_iter()
            .map(|(_, path)| Item {
                path,
                how: How::Auto,
                leaves: None,
            })
            .collect()
    } else {
        a.paths
            .iter()
            .map(|p| Item {
                path: clean_path(p),
                how: How::Auto,
                leaves: None,
            })
            .collect()
    };
    let log = Log::new(&ctx.state_dir);
    if !a.dry_run {
        if !ctx.two_way {
            bail!(
                "vault {} is pull-only (mode = \"pull-only\"): it only reports conflicts. Resolving writes to the server; use --dry-run to see what would be done, or `lsync vault edit {} --mode two-way`",
                ctx.vault,
                ctx.vault
            );
        }
        if ctx.remote.locked {
            // A lock makes devices fetch again before they sync; resolving
            // on the server is no device's sync, and works on what the
            // server holds now (as the devices it accepted do).
            tracing::warn!(
                "the remote database is locked (rebuilt, or a rebuild under way); resolving on the server as it is now"
            );
        }
        // Where undo depends on it: the log must be writable before the
        // server is changed, and a folder lsync does not run is not written.
        let inside = ctx.state_dir.starts_with(&ctx.folder);
        if inside && ctx.index.is_none() && ctx.served.is_none() {
            bail!(
                "the state folder {} is inside the vault folder {}, which lsync does not sync here; the resolution log would be written into it. Give the vault a state folder outside it (`lsync vault edit {} --state-dir DIR`)",
                ctx.state_dir.display(),
                ctx.folder.display(),
                ctx.vault
            );
        }
        log.check()?;
    }
    let settings = cx::settings();
    let mut results = Vec::new();
    for item in items {
        // One document's trouble (a body that does not decrypt, a lost
        // connection mid-way) is its own result; the batch goes on.
        let r = match resolve_one(ctx, &settings, &item, a.dry_run, &log).await {
            Ok(r) => r,
            Err(e) => {
                let mut r = ItemResult::new(&item.path, &item.how);
                r.status = "failed";
                r.detail = Some(format!("{e:#}"));
                r
            }
        };
        if !a.json {
            print_result(&r, a.dry_run);
        }
        results.push(r);
    }
    let unresolved = results.iter().filter(|r| !r.ok()).count();
    if a.json {
        let mut v = ctx.header();
        v["dry_run"] = json!(a.dry_run);
        v["summary"] = json!({
            "items": results.len(),
            "resolved": results.iter().filter(|r| matches!(r.status, "resolved" | "would_resolve")).count(),
            "unresolved": unresolved,
        });
        v["results"] = serde_json::to_value(&results)?;
        v["note"] = json!(ctx.runs_here());
        println!("{}", serde_json::to_string_pretty(&v)?);
    } else if a.dry_run {
        println!("dry run: nothing was written");
    } else if results.iter().any(|r| r.written_rev.is_some() || !r.removed.is_empty()) {
        println!("{}", ctx.runs_here());
    }
    Ok(if unresolved == 0 { 0 } else { EXIT_UNRESOLVED })
}

fn print_result(r: &ItemResult, dry_run: bool) {
    let what = match r.status {
        "resolved" | "would_resolve" => {
            let kept = match r.keep {
                Some("content") => "new content stored on the winner".to_string(),
                Some("leaf") => format!("{} kept (stored on the winner)", r.kept_rev.as_deref().unwrap_or("?")),
                _ => format!("{} kept", r.kept_rev.as_deref().unwrap_or("the winner")),
            };
            format!(
                "{}{} ({}): {kept}; {} {}",
                if dry_run { "would be " } else { "" },
                "resolved",
                r.rule.as_deref().unwrap_or(r.how),
                if dry_run { "would remove" } else { "removed" },
                r.removed.join(", ")
            )
        }
        "open" => {
            let before = if r.removed.is_empty() {
                String::new()
            } else {
                format!(
                    "; {} {} first",
                    if dry_run { "would remove" } else { "removed" },
                    r.removed.join(", ")
                )
            };
            format!(
                "open: {}{}{before}",
                r.reason.as_deref().unwrap_or("open"),
                r.detail.as_deref().map(|d| format!(" ({d})")).unwrap_or_default()
            )
        }
        s => format!(
            "{}: {}",
            s.replace('_', " "),
            r.detail.as_deref().or(r.reason.as_deref()).unwrap_or("")
        ),
    };
    let log = r.log_id.map(|i| format!(" [log {i}]")).unwrap_or_default();
    println!("{}: {what}{log}", r.path);
}

/// The leaf `--keep local|remote|REV` names.
fn keep_target(ctx: &Ctx, c: &Conflict, k: &str) -> std::result::Result<String, String> {
    let local = || -> std::result::Result<String, String> {
        let Some(ix) = &ctx.index else {
            return Err(format!(
                "there is no local version: lsync keeps no index for vault {} on this machine (it does not sync it here). Name the leaf to keep by its revision (`lsync conflicts show {}`)",
                ctx.vault, c.path
            ));
        };
        let row = ix
            .by_doc(&c.id)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("{} is not in this machine's index", c.path))?;
        if row.state == State::Dirty {
            return Err(format!(
                "{} has local changes that are not on the server yet; sync first, or give the content with --content-file",
                c.path
            ));
        }
        let rev = row
            .base_rev
            .ok_or_else(|| format!("{} has no synced revision in this machine's index", c.path))?;
        if c.leaf(&rev).is_none() {
            return Err(format!(
                "the local version of {} ({rev}) is not one of its live leaves ({})",
                c.path,
                c.revs().join(", ")
            ));
        }
        Ok(rev)
    };
    match k {
        "local" => local(),
        "remote" => {
            let l = local()?;
            let others: Vec<String> = c.revs().into_iter().filter(|r| *r != l).collect();
            match others.as_slice() {
                [one] => Ok(one.clone()),
                _ => Err(format!(
                    "{} has {} leaves besides the local one ({}); name the one to keep by its revision",
                    c.path,
                    others.len(),
                    others.join(", ")
                )),
            }
        }
        rev => c.find_rev(rev).map(|l| l.rev.clone()),
    }
}

async fn resolve_one(
    ctx: &Ctx,
    settings: &livesync_merge::Settings,
    item: &Item,
    dry_run: bool,
    log: &Log,
) -> Result<ItemResult> {
    let mut out = ItemResult::new(&item.path, &item.how);
    let c = match ctx.remote.read_path(&item.path, ctx.index.as_ref()).await? {
        Some(c) => c,
        None => {
            out.status = "not_conflicted";
            out.detail = Some("no open conflict".into());
            if let Some(want) = &item.leaves {
                if want.len() > 1 {
                    out.status = "changed";
                    out.detail = Some("the plan expected a conflict, and there is none now".into());
                }
            }
            return Ok(out);
        }
    };
    out.id = Some(c.id.clone());
    if let Some(want) = &item.leaves {
        let mut want = want.clone();
        let mut have = c.revs();
        want.sort();
        have.sort();
        if want != have {
            out.status = "changed";
            out.detail = Some(format!(
                "the leaves are {} now, not {} as in the plan; nothing written",
                have.join(", "),
                want.join(", ")
            ));
            out.remaining = c.losers.iter().map(|l| l.rev.clone()).collect();
            return Ok(out);
        }
    }
    let (resolution, open): (Option<Resolution>, Option<(String, String)>) = match &item.how {
        How::Auto => {
            let p = cx::auto_plan(&c, settings);
            out.rule = Some(p.rule.clone());
            let open = (p.outcome == "open").then(|| {
                (
                    p.reason.clone().unwrap_or_else(|| "open".into()),
                    p.detail.clone().unwrap_or_default(),
                )
            });
            (p.resolution, open)
        }
        How::Keep(k) => match keep_target(ctx, &c, k) {
            Ok(rev) => {
                out.rule = Some("keep".into());
                (Some(cx::keep_only(&c, Keep::Leaf(rev))), None)
            }
            Err(e) => {
                out.status = "refused";
                out.detail = Some(e);
                out.remaining = c.losers.iter().map(|l| l.rev.clone()).collect();
                return Ok(out);
            }
        },
        How::Content { bytes, .. } => {
            out.rule = Some("content".into());
            (Some(cx::keep_only(&c, Keep::Content(bytes.clone()))), None)
        }
    };
    if let Some((reason, detail)) = &open {
        out.reason = Some(reason.clone());
        out.detail = Some(detail.clone());
    }
    let Some(res) = resolution else {
        out.status = "open";
        out.remaining = c.losers.iter().map(|l| l.rev.clone()).collect();
        return Ok(out);
    };
    let (keep, kept_rev) = match &res.keep {
        Keep::Winner => ("winner", Some(c.winner.rev.clone())),
        Keep::Leaf(r) => ("leaf", Some(r.clone())),
        Keep::Content(_) => ("content", None),
    };
    out.keep = Some(keep);
    out.kept_rev = kept_rev.clone();
    out.writes_content = res.keep != Keep::Winner;
    out.content_hash = cx::result_hash(&c, &res);
    if dry_run {
        out.status = if open.is_some() { "open" } else { "would_resolve" };
        out.removed = res.remove.clone();
        out.remaining = c
            .revs()
            .into_iter()
            .skip(1)
            .filter(|r| !res.remove.contains(r))
            .collect();
        return Ok(out);
    }
    let applied: Applied = ctx.remote.apply(&c, &res).await?;
    out.written_rev = applied.written_rev.clone();
    out.removed = applied.removed.clone();
    out.not_removed = applied
        .not_removed
        .iter()
        .map(|(r, why)| json!({"rev": r, "why": why}))
        .collect();
    out.remaining = c
        .revs()
        .into_iter()
        .skip(1)
        .filter(|r| !applied.removed.contains(r))
        .collect();
    if let Some(why) = &applied.refused {
        out.status = "changed";
        out.detail = Some(why.clone());
        return Ok(out);
    }
    if applied.written_rev.is_some() || !applied.removed.is_empty() {
        let mut removed_hashes = BTreeMap::new();
        for r in &applied.removed {
            removed_hashes.insert(r.clone(), c.leaf(r).and_then(Leaf::hash));
        }
        let rec = Record {
            id: 0,
            time: String::new(),
            time_ms: 0,
            vault: ctx.vault.clone(),
            database: ctx.database.clone(),
            doc_id: c.id.clone(),
            path: c.path.clone(),
            how: item.how.name().into(),
            rule: out.rule.clone().unwrap_or_default(),
            choice: match &item.how {
                How::Keep(k) => Some(k.clone()),
                How::Content { from, .. } => Some(from.clone()),
                How::Auto => None,
            },
            winner_rev: c.winner.rev.clone(),
            written_rev: applied.written_rev.clone(),
            kept_rev,
            removed_revs: applied.removed.clone(),
            content_hash: applied.content_hash.clone(),
            removed_hashes,
            undoes: None,
        };
        out.log_id = Some(log.append(rec)?);
    }
    out.status = if open.is_some() {
        "open"
    } else if applied.complete() {
        "resolved"
    } else {
        out.detail = Some("some leaves changed since they were read and were left as they are".into());
        "changed"
    };
    Ok(out)
}

// ---------------------------------------------------------------------------
// The log

/// One resolution, as `conflicts.jsonl` keeps it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Record {
    /// Counts up from 1 in this log.
    pub id: u64,
    /// UTC, RFC 3339.
    pub time: String,
    pub time_ms: i64,
    pub vault: String,
    pub database: String,
    pub doc_id: String,
    pub path: String,
    /// `auto`, `keep`, `content` or `undo`.
    pub how: String,
    /// The deciding rule for `auto` (`identical`, `edit_beats_delete`,
    /// `lines`, `frontmatter`, `object`), else `keep`, `content`, `undo`.
    pub rule: String,
    /// What was given: the `--keep` value, the content file, or `None`.
    pub choice: Option<String>,
    /// The winning revision the resolution started from.
    pub winner_rev: String,
    /// The new winning revision, when content was stored on the winner.
    pub written_rev: Option<String>,
    /// The leaf whose content the winner holds now (`None`: new content).
    pub kept_rev: Option<String>,
    pub removed_revs: Vec<String>,
    /// xxh64 of the content the winner holds now.
    pub content_hash: Option<String>,
    /// xxh64 of each removed leaf's content.
    pub removed_hashes: BTreeMap<String, Option<String>>,
    /// For `undo`: the resolution it undid.
    #[serde(default)]
    pub undoes: Option<u64>,
}

struct Log {
    path: PathBuf,
}

impl Log {
    fn new(state_dir: &Path) -> Log {
        Log {
            path: state_dir.join("conflicts.jsonl"),
        }
    }

    fn open(&self) -> Result<std::fs::File> {
        if let Some(d) = self.path.parent() {
            std::fs::create_dir_all(d).with_context(|| format!("creating {}", d.display()))?;
        }
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .read(true)
            .open(&self.path)
            .with_context(|| format!("opening the resolution log {}", self.path.display()))
    }

    /// The log can be written (it is created if need be).
    fn check(&self) -> Result<()> {
        self.open().map(|_| ())
    }

    fn read(&self) -> Result<Vec<Record>> {
        let text = match std::fs::read_to_string(&self.path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
            Err(e) => return Err(e).with_context(|| format!("reading {}", self.path.display())),
        };
        let mut out = Vec::new();
        for (i, line) in text.lines().enumerate().filter(|(_, l)| !l.trim().is_empty()) {
            out.push(
                serde_json::from_str(line)
                    .with_context(|| format!("{} line {}: not a resolution record", self.path.display(), i + 1))?,
            );
        }
        Ok(out)
    }

    /// Append a record with the next id and the time now; returns the id.
    fn append(&self, mut rec: Record) -> Result<u64> {
        let f = self.open()?;
        let _lock = FileLock::exclusive(&f)?;
        let next = self.read()?.iter().map(|r| r.id).max().unwrap_or(0) + 1;
        let now = livesync_engine::vaultfs::now_ms();
        rec.id = next;
        rec.time_ms = now;
        rec.time = utc(now);
        let mut line = serde_json::to_string(&rec)?;
        line.push('\n');
        (&f).write_all(line.as_bytes())
            .and_then(|_| f.sync_data())
            .with_context(|| format!("writing {}", self.path.display()))?;
        Ok(next)
    }
}

/// An advisory lock on the log while a record is appended.
struct FileLock<'a> {
    #[cfg_attr(not(unix), allow(dead_code))]
    file: &'a std::fs::File,
}

impl<'a> FileLock<'a> {
    fn exclusive(file: &'a std::fs::File) -> Result<Self> {
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            // SAFETY: flock on a descriptor this File owns.
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
                return Err(std::io::Error::last_os_error()).context("locking the resolution log");
            }
        }
        Ok(FileLock { file })
    }
}

impl Drop for FileLock<'_> {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            // SAFETY: as above.
            unsafe { libc::flock(self.file.as_raw_fd(), libc::LOCK_UN) };
        }
    }
}

fn history(log: &Log, json: bool) -> Result<u8> {
    let recs = log.read()?;
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({"log": log.path.display().to_string(), "resolutions": recs}))?
        );
        return Ok(0);
    }
    if recs.is_empty() {
        println!("no resolutions recorded ({})", log.path.display());
        return Ok(0);
    }
    for r in &recs {
        let kept = match (&r.kept_rev, &r.written_rev) {
            (Some(k), Some(w)) => format!("kept {k} as {w}"),
            (Some(k), None) => format!("kept {k}"),
            (None, Some(w)) => format!("new content as {w}"),
            (None, None) => "kept the winner".into(),
        };
        let removed = if r.removed_revs.is_empty() {
            String::new()
        } else {
            format!(", removed {}", r.removed_revs.join(", "))
        };
        let undoes = r.undoes.map(|u| format!(" (undoes {u})")).unwrap_or_default();
        println!(
            "{:>4}  {}  {}  {} ({}){undoes}: {kept}{removed}",
            r.id, r.time, r.path, r.how, r.rule
        );
    }
    println!("({})", log.path.display());
    Ok(0)
}

// ---------------------------------------------------------------------------
// undo

async fn undo(ctx: &Ctx, id: u64, rev: Option<String>, dry_run: bool, json: bool) -> Result<u8> {
    let log = Log::new(&ctx.state_dir);
    let recs = log.read()?;
    let Some(rec) = recs.iter().find(|r| r.id == id) else {
        bail!("no resolution {id} in {}", log.path.display());
    };
    let target = match (&rev, rec.removed_revs.as_slice()) {
        (Some(r), removed) => removed
            .iter()
            .find(|x| *x == r || x.starts_with(r.as_str()))
            .cloned()
            .ok_or_else(|| anyhow!("resolution {id} did not remove {r} (it removed {})", removed.join(", ")))?,
        (None, [one]) => one.clone(),
        (None, []) => bail!("resolution {id} removed no leaf; there is nothing to bring back"),
        (None, many) => bail!(
            "resolution {id} removed {} leaves ({}); name the one to bring back with --rev",
            many.len(),
            many.join(", ")
        ),
    };
    if !dry_run && !ctx.two_way {
        bail!("vault {} is pull-only: undo writes to the server", ctx.vault);
    }
    let Some(cur) = ctx.remote.current(&rec.doc_id).await? else {
        bail!(
            "{} is gone from the server; there is no winner to bring {target} back onto",
            rec.path
        );
    };
    if cur
        .get("_conflicts")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty())
    {
        bail!(
            "{} is in conflict again; resolve that first (`lsync conflicts show {}`)",
            rec.path,
            rec.path
        );
    }
    if cur.get("deleted").and_then(Value::as_bool) == Some(true) {
        bail!(
            "{} is deleted on the server now; undo brings content back only onto a live file",
            rec.path
        );
    }
    let Some((content, deleted)) = ctx
        .remote
        .revision_content(&rec.doc_id, &target, ctx.index.as_ref())
        .await?
    else {
        bail!(
            "the content of {target} is gone: the server compacted it away, and this machine's history does not have it"
        );
    };
    if deleted {
        bail!("{target} was a deletion; to delete {} again, delete the file", rec.path);
    }
    let hash = livesync_engine::vaultfs::hash_bytes(&content);
    if let Some(Some(want)) = rec.removed_hashes.get(&target) {
        if *want != hash {
            bail!("the content read for {target} does not match the hash the log recorded ({want}); nothing written");
        }
    }
    let current_rev = cur.get("_rev").and_then(Value::as_str).unwrap_or_default().to_string();
    if dry_run {
        let v = json!({"dry_run": true, "undoes": id, "path": rec.path, "brings_back": target, "onto": current_rev, "content_hash": hash});
        if json {
            println!("{}", serde_json::to_string_pretty(&v)?);
        } else {
            println!(
                "{}: would bring back {target} onto {current_rev}; dry run: nothing was written",
                rec.path
            );
        }
        return Ok(0);
    }
    log.check()?;
    let Some(written) = ctx.remote.write_on(&cur, &content).await? else {
        eprintln!(
            "{}: the file changed on the server meanwhile; nothing written",
            rec.path
        );
        return Ok(EXIT_UNRESOLVED);
    };
    let new = Record {
        id: 0,
        time: String::new(),
        time_ms: 0,
        vault: ctx.vault.clone(),
        database: ctx.database.clone(),
        doc_id: rec.doc_id.clone(),
        path: rec.path.clone(),
        how: "undo".into(),
        rule: "undo".into(),
        choice: Some(target.clone()),
        winner_rev: current_rev,
        written_rev: Some(written.clone()),
        kept_rev: Some(target.clone()),
        removed_revs: vec![],
        content_hash: Some(hash.clone()),
        removed_hashes: BTreeMap::new(),
        undoes: Some(id),
    };
    let log_id = log.append(new)?;
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(
                &json!({"dry_run": false, "undoes": id, "path": rec.path, "brought_back": target, "written_rev": written, "content_hash": hash, "log_id": log_id})
            )?
        );
    } else {
        println!(
            "{}: brought back {target} as {written} [log {log_id}]; {}",
            rec.path,
            ctx.runs_here()
        );
    }
    Ok(0)
}
