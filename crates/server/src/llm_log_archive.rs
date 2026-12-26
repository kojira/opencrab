//! 古い `llm_logs` を zip へ書き出して DB から外す（#337）。
//!
//! `llm_logs` は 1 行に「プロンプト全文 + 応答」を丸ごと保存するため肥大しやすく
//! （実測で DB の 97% / 3.3GB）、再起動前の DB バックアップを重くしている。デバッグ用に
//! 直近は残しつつ、保持期間より古い**月**を丸ごと JSONL に書き出して zip 圧縮し、
//! DB からその行を外す。
//!
//! # 絶対の安全則（オーナー方針「勝手に LLM ログ消そうとしないで？」）
//!
//! **書き出し → 検証 → 削除** の順を崩さない。各月について
//! 1. 対象行の id を DB から読み出す（`list_llm_log_ids_for_month`）。本文は持たない。
//! 2. 本文を少しずつ（[`WRITE_CHUNK_ROWS`] 行ずつ）読みながら JSONL を zip に書く
//!    （`.tmp` に書いてから最終名へ rename = 原子的差し替え）。
//! 3. 書いた zip を**読み直して**行数と id 集合が一致することを検証する。
//! 4. 検証を通ったときだけ、**読み出した id だけ**を単一トランザクションで削除する。
//!
//! 2 か 3 で失敗したら `?` で早期 return し、その月は**消さない**。月の述語ではなく
//! id 指定で消すので、アーカイブ後に挿入された同月の新しい行を巻き込まない。冪等：
//! 2 回流しても、削除済みの月は行が無いので何もしない。書いた後・削除前に落ちても、
//! 次回は行がまだ DB にあるので zip を上書きし直して削除する（内容は決定的）。
//!
//! # 対象月の選び方
//!
//! **月末がカットオフ（now - retention_days）より前**の月だけを対象にする。すなわち
//! カットオフをまたぐ「境界の月」は丸ごと残す。行単位で 30 日ちょうどに切らないのは、
//! 部分月ファイルの追記や再書き出しを避けて冪等性を単純に保つため。実際の保持は
//! 最大 1 か月ぶん長くなりうるが、目的（直近をデバッグ用に残す）には十分。
//!
//! `memory_sessions`（会話ログ = 記憶の本体）には手を出さない。対象は `llm_logs` のみ。
//!
//! # VACUUM はしない
//!
//! 行を消しても SQLite のファイルは縮まない（空き領域として再利用される）。3.4GB の
//! `VACUUM` は長時間 DB をロックするため稼働中に走らせるべきでなく、この自動ループでは
//! 一切実行しない。空き回収は運用者が手動コマンド（`opencrab-vacuum` バイナリ）で
//! サーバ停止中に行う。

use std::collections::HashSet;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use chrono::{DateTime, NaiveDate, TimeZone, Utc};

use opencrab_db::queries::LlmLogRow;
use opencrab_db::Db;

/// 本文を DB から一度に読む行数（D-1165）。
///
/// 1 行にプロンプト全文が入り、本番では 1 か月で数 GB になる。月をまとめて読むと
/// その分だけメモリを確保し、手放しても OS に返らずに残る（実測 4.6GB）。
/// 少しずつ読めば、確保は「この行数ぶん」で頭打ちになる。
const WRITE_CHUNK_ROWS: usize = 64;

/// 1 か月ぶんのアーカイブ結果。
#[derive(Debug, Clone)]
pub struct MonthArchived {
    pub month: String,
    pub archived_rows: usize,
    pub deleted_rows: usize,
    pub path: PathBuf,
}

/// アーカイブ 1 回ぶんの結果（ログ / テスト用）。
#[derive(Debug, Default)]
pub struct ArchiveReport {
    /// 書き出して削除まで完了した月。
    pub months: Vec<MonthArchived>,
    /// 月単位で失敗したもの（`月: 理由`）。失敗した月は削除していない。
    pub errors: Vec<String>,
}

impl ArchiveReport {
    pub fn did_anything(&self) -> bool {
        !self.months.is_empty() || !self.errors.is_empty()
    }
    pub fn total_archived(&self) -> usize {
        self.months.iter().map(|m| m.archived_rows).sum()
    }
    pub fn total_deleted(&self) -> usize {
        self.months.iter().map(|m| m.deleted_rows).sum()
    }
}

/// 前回 tick を成功させた時刻を残すマーカー名（archive_dir 直下）。
///
/// **なぜ永続化するか**: 素朴に `loop { sleep(interval); … }` にすると、タイマは
/// プロセス起動時刻を起点にする。このワークスペースは再起動が頻繁で、`interval`
/// （既定 86400 秒）より短い間隔で再起動すると tick が一度も来ず、DB 縮小が黙って
/// 達成されない。マーカーに前回実行時刻を書いておき、**経過時間**で発火判定すれば
/// 再起動をまたいでも「前回から interval 経った / 一度も走っていない」なら発火する。
const LAST_RUN_MARKER: &str = ".llm_log_archive_last_run";

/// 起動直後のブートストームを避けるための初回判定までの待ち。判定自体は経過時間ベース
/// なので、この待ちの後すぐ（マーカーが無い / 古ければ）初回 tick が走る。
const STARTUP_DELAY: Duration = Duration::from_secs(180);

/// 「まだ発火時刻でない」ときの再判定間隔の上限。再起動直後にマーカー起点で速やかに
/// 発火できるよう、長くても 1 時間で一度は判定に戻る。
const POLL_CAP: Duration = Duration::from_secs(3600);

fn last_run_path(archive_dir: &Path) -> PathBuf {
    archive_dir.join(LAST_RUN_MARKER)
}

/// マーカーから前回実行時刻を読む。無い / 壊れていれば `None`（= 一度も走っていない扱い）。
fn read_last_run(path: &Path) -> Option<DateTime<Utc>> {
    let s = std::fs::read_to_string(path).ok()?;
    DateTime::parse_from_rfc3339(s.trim())
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}

/// 前回実行時刻を書き込む（原子性は不要: 次回はここを読むだけ、壊れていれば None 扱い）。
fn write_last_run(path: &Path, when: DateTime<Utc>) -> Result<()> {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    std::fs::write(path, when.to_rfc3339())
        .with_context(|| format!("write last-run marker: {}", path.display()))?;
    Ok(())
}

/// 発火すべきか。**マーカーが無ければ常に発火**（一度も走っていない = すぐ回す）。
/// あれば「now - 前回 >= interval」で判定する。プロセス起動時刻には依らないので
/// 再起動をまたいでも成り立つ。
fn is_due(last_run: Option<DateTime<Utc>>, now: DateTime<Utc>, interval: chrono::Duration) -> bool {
    match last_run {
        None => true,
        Some(prev) => now.signed_duration_since(prev) >= interval,
    }
}

/// 発火時刻なら 1 回ぶんアーカイブし、成功したらマーカーを更新する（同期・テスト可能）。
///
/// - まだ発火時刻でなければ `Ok(None)`（マーカーは触らない）。
/// - `archive_llm_logs` が Err を返したらマーカーを更新しない（次回また発火して再試行）。
/// - 月単位の失敗は `report.errors` に積むだけで tick 自体は成功とみなし、マーカーを更新する
///   （失敗した月は次の interval でまた対象になる）。
fn run_tick_if_due(
    db: &Db,
    archive_dir: &Path,
    retention_days: i64,
    interval: chrono::Duration,
    now: DateTime<Utc>,
) -> Result<Option<ArchiveReport>> {
    let marker = last_run_path(archive_dir);
    if !is_due(read_last_run(&marker), now, interval) {
        return Ok(None);
    }
    let report = archive_llm_logs(db, archive_dir, retention_days, now)?;
    write_last_run(&marker, now)?;
    Ok(Some(report))
}

/// アーカイブループを起動する（プロセス生存期間の常駐タスク）。
///
/// 日次程度で十分なので `interval_secs` は最低 3600 秒に丸める。重い I/O と同期 DB を
/// 触るので `spawn_blocking` に載せ、async ランタイムを塞がない。発火判定は永続化した
/// マーカー起点の経過時間で行うので、**再起動を頻繁に挟んでも発火する**（`LAST_RUN_MARKER`）。
///
/// D-1113: `[llm_log_archive]` (enabled / interval / retention / dir) is read from the live
/// config on every tick, so editing the file takes effect without a restart. While disabled
/// the loop only rechecks the config.
pub fn spawn_llm_log_archive_loop(state: crate::AppState) {
    tokio::spawn(async move {
        tracing::info!("llm_log archive loop started");
        // 起動直後の集中 I/O を避けるため少しだけ待ってから初回判定に入る。
        tokio::time::sleep(STARTUP_DELAY).await;
        loop {
            let config = state.config();
            let settings = &config.llm_log_archive;
            let interval_secs = settings.interval_secs.max(3600);
            let interval = Duration::from_secs(interval_secs);
            if !settings.enabled {
                tokio::time::sleep(crate::config::DISABLED_LOOP_RECHECK).await;
                continue;
            }
            let chrono_interval = chrono::Duration::seconds(interval_secs as i64);
            let retention_days = settings.retention_days;
            let db = state.db.clone();
            let dir = archive_dir(&config);
            let res = tokio::task::spawn_blocking(move || {
                run_tick_if_due(&db, &dir, retention_days, chrono_interval, Utc::now())
            })
            .await;
            match res {
                Ok(Ok(Some(report))) => {
                    // 動いたことを必ず観測できるよう、対象ゼロでも INFO を出す。
                    tracing::info!(
                        months = report.months.len(),
                        archived_rows = report.total_archived(),
                        deleted_rows = report.total_deleted(),
                        errors = report.errors.len(),
                        "llm_log archive tick ran"
                    );
                    for e in &report.errors {
                        tracing::warn!(detail = %e, "llm_log archive month failed (not deleted)");
                    }
                    tokio::time::sleep(interval).await;
                }
                Ok(Ok(None)) => {
                    // まだ発火時刻でない。上限つきで待って再判定（再起動直後の取りこぼし防止）。
                    tokio::time::sleep(interval.min(POLL_CAP)).await;
                }
                Ok(Err(e)) => {
                    tracing::warn!(error = %format!("{e:#}"), "llm_log archive tick failed");
                    tokio::time::sleep(interval).await;
                }
                Err(e) => {
                    tracing::warn!(error = %e, "llm_log archive task join failed");
                    tokio::time::sleep(interval).await;
                }
            }
        }
    });
}

/// 出力先。未指定なら DB ファイルの親 + `archive`（DB と同じボリューム = 内蔵ディスクに置かない）。
fn archive_dir(config: &crate::config::AppConfig) -> PathBuf {
    if config.llm_log_archive.dir.trim().is_empty() {
        Path::new(&config.database.path)
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("archive")
    } else {
        PathBuf::from(&config.llm_log_archive.dir)
    }
}

/// 保持期間より古い月を書き出して DB から外す（同期）。
///
/// `now` は注入可能（テスト用）。ディレクトリ作成に失敗した場合は**何も削除せず**
/// Err を返す。個々の月の失敗は `report.errors` に積んで次の月へ進む（その月は消さない）。
pub fn archive_llm_logs(
    db: &Db,
    archive_dir: &Path,
    retention_days: i64,
    now: DateTime<Utc>,
) -> Result<ArchiveReport> {
    // 出力先を用意（失敗したら 1 行も消さずに Err）。
    std::fs::create_dir_all(archive_dir)
        .with_context(|| format!("failed to create archive dir: {}", archive_dir.display()))?;

    let months = {
        let conn = db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock failed: {e}"))?;
        opencrab_db::queries::list_llm_log_months(&conn)?
    };

    let mut report = ArchiveReport::default();
    for (month, _count) in months {
        if !month_is_eligible(&month, retention_days, now) {
            continue;
        }
        match archive_one_month(db, archive_dir, &month) {
            Ok(Some(outcome)) => report.months.push(outcome),
            Ok(None) => {} // 対象行が無かった（他ループとの競合等）
            Err(e) => report.errors.push(format!("{month}: {e:#}")),
        }
    }
    Ok(report)
}

/// 月 `YYYY-MM` が「月末 < カットオフ」を満たすか。
///
/// 月内の全行は「翌月 1 日 00:00 UTC」より前。これがカットオフ（now - retention_days）
/// 以下なら、その月の全行はカットオフより古い = 対象。パースできない月名は対象外。
fn month_is_eligible(month: &str, retention_days: i64, now: DateTime<Utc>) -> bool {
    let Some(first_of_next) = first_of_next_month(month) else {
        return false;
    };
    let cutoff = now - chrono::Duration::days(retention_days);
    first_of_next <= cutoff
}

/// `YYYY-MM` → 翌月 1 日 00:00:00 UTC。
fn first_of_next_month(month: &str) -> Option<DateTime<Utc>> {
    let (y, m) = month.split_once('-')?;
    let year: i32 = y.parse().ok()?;
    let mon: u32 = m.parse().ok()?;
    if !(1..=12).contains(&mon) {
        return None;
    }
    let (ny, nm) = if mon == 12 {
        (year + 1, 1)
    } else {
        (year, mon + 1)
    };
    let date = NaiveDate::from_ymd_opt(ny, nm, 1)?;
    let naive = date.and_hms_opt(0, 0, 0)?;
    Some(Utc.from_utc_datetime(&naive))
}

/// 1 か月を書き出して検証し、成功したら削除する。対象行ゼロなら `Ok(None)`。
///
/// 書き出し（`write_jsonl_zip`）か検証（`verify_zip`）が失敗すると `?` で早期 return し、
/// **削除に到達しない**。これが「書き出せていないログを消さない」の実装本体。
fn archive_one_month(db: &Db, dir: &Path, month: &str) -> Result<Option<MonthArchived>> {
    archive_one_month_with(db, dir, month, write_jsonl_zip)
}

/// `archive_one_month` の本体。書き出し関数を注入できるようにして、テストで
/// **検証を失敗させたときにフル経路で削除へ到達しない**ことを固定できるようにする。
fn archive_one_month_with(
    db: &Db,
    dir: &Path,
    month: &str,
    write_fn: impl Fn(&Path, &str, &Db, &[String]) -> Result<()>,
) -> Result<Option<MonthArchived>> {
    // ① 対象行を id で確定（DB ロックは読み出しの間だけ保持）。本文はここでは読まない。
    let ids = {
        let conn = db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock failed: {e}"))?;
        opencrab_db::queries::list_llm_log_ids_for_month(&conn, month)?
    };
    if ids.is_empty() {
        return Ok(None);
    }

    let inner_name = format!("llm_logs-{month}.jsonl");
    let canonical = dir.join(format!("llm_logs-{month}.jsonl.zip"));
    // 既に同月の zip があるなら**上書きしない**（#341 提案2）。通常は「空になった古い月へ
    // 遅延 insert / クロック巻き戻しで 1 行だけ入る」希少ケースで、素朴に上書きすると
    // その 1 行だけの zip が過去にアーカイブ済みの行を持つ旧 zip を潰し、「消えて zip も無い」
    // 唯一の残存経路になる。別名で書くことで旧 zip を保全する（クラッシュ復旧の再書き出しも
    // 別名になるだけで、内容は決定的・削除は id 指定なので安全）。
    let final_path = if canonical.exists() {
        let stamp = Utc::now().format("%Y%m%dT%H%M%S%.3fZ");
        dir.join(format!("llm_logs-{month}-{stamp}.jsonl.zip"))
    } else {
        canonical
    };
    let final_name = final_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| format!("llm_logs-{month}.jsonl.zip"));
    let tmp_path = dir.join(format!("{final_name}.tmp"));

    // ② tmp に書き出す（I/O 失敗はここで Err → 削除しない）。書き出しの中で zip 本体を
    //    fsync するので、page cache に残ったまま消える窓を塞ぐ。
    if let Err(e) = write_fn(&tmp_path, &inner_name, db, &ids) {
        // 書きかけの tmp を残さない（数 GB になりうる）。DB 行は消していない。
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e).with_context(|| format!("failed to write archive for {month}"));
    }

    // ③ 書いた tmp を読み直して検証（不一致は Err → 削除しない）。
    verify_zip(&tmp_path, &inner_name, &ids)
        .with_context(|| format!("verification failed for {month}"))?;

    // rename は原子的（同一ディレクトリ）。tmp と最終の内容は同一なので tmp の検証で足りる。
    std::fs::rename(&tmp_path, &final_path)
        .with_context(|| format!("failed to finalize archive for {month}"))?;

    // rename を永続化するため親ディレクトリも fsync する（電源断/カーネルパニックで
    // 「DB の削除は永続・zip は page cache のまま消失」の窓を塞ぐ）。ディレクトリ fsync は
    // 一部の FS/プラットフォームで非対応なので**ベストエフォート**（失敗しても削除は止めない:
    // zip 本体は既に fsync 済みで、最悪でも rename の耐久性が従来どおりに戻るだけ）。
    if let Err(e) = fsync_dir(dir) {
        tracing::warn!(
            error = %format!("{e:#}"),
            dir = %dir.display(),
            "failed to fsync archive dir (continuing; rename durability unchanged)"
        );
    }

    // ④ 検証済みの id だけを単一トランザクションで削除。
    let deleted = {
        let mut conn = db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock failed: {e}"))?;
        opencrab_db::queries::delete_llm_logs_by_ids(&mut conn, &ids)?
    };

    Ok(Some(MonthArchived {
        month: month.to_string(),
        archived_rows: ids.len(),
        deleted_rows: deleted,
        path: final_path,
    }))
}

/// `ids` の行を JSONL（1 行 = 1 行の完全な JSON）にして zip（deflate）へ書き出す。
///
/// `LlmLogRow` の `Serialize` をそのまま使うので、各行は**そのまま復元できる**。
/// 本文は [`WRITE_CHUNK_ROWS`] 行ずつ読んで書き、月全体をメモリに持たない（D-1165）。
/// DB ロックは各まとまりを読む間だけ持つ。書く途中で行が消えていたら Err（消さない）。
/// 1 か月で 4GB を超えうるので ZIP64（`large_file`）で書く。
fn write_jsonl_zip(path: &Path, inner_name: &str, db: &Db, ids: &[String]) -> Result<()> {
    let file = std::fs::File::create(path)
        .with_context(|| format!("create zip file: {}", path.display()))?;
    let mut zip = zip::ZipWriter::new(std::io::BufWriter::new(file));
    let opts = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .large_file(true);
    zip.start_file(inner_name, opts)?;
    for chunk in ids.chunks(WRITE_CHUNK_ROWS) {
        let rows = {
            let conn = db
                .lock()
                .map_err(|e| anyhow::anyhow!("DB lock failed: {e}"))?;
            opencrab_db::queries::list_llm_logs_by_ids(&conn, chunk)?
        };
        if rows.len() != chunk.len() {
            bail!(
                "rows vanished while writing: expected {}, read {}",
                chunk.len(),
                rows.len()
            );
        }
        for row in &rows {
            serde_json::to_writer(&mut zip, row)?;
            zip.write_all(b"\n")?;
        }
    }
    // `finish` は内側の writer を返す。削除する前に zip 本体を fsync して、page cache に
    // 残ったまま電源断で消える窓を塞ぐ（親ディレクトリの fsync は rename 後に別途行う）。
    let file = zip
        .finish()?
        .into_inner()
        .map_err(|e| anyhow::anyhow!("flush zip file: {}", e.error()))?;
    file.sync_all()
        .with_context(|| format!("fsync zip file: {}", path.display()))?;
    Ok(())
}

/// ディレクトリを fsync する（`rename` の耐久性確保）。unix では dir fd を fsync する。
/// 呼び出し側はこれをベストエフォート扱いする（失敗しても削除は止めない）。
fn fsync_dir(dir: &Path) -> Result<()> {
    let f = std::fs::File::open(dir)
        .with_context(|| format!("open dir for fsync: {}", dir.display()))?;
    f.sync_all()
        .with_context(|| format!("fsync dir: {}", dir.display()))?;
    Ok(())
}

/// 書いた zip を読み直し、行数と id 集合が DB 由来の `ids` と一致することを検証する。
///
/// 各行が `LlmLogRow` として parse できることも同時に確かめる（壊れた行を検出）。
/// 1 行ずつ読み、持つのは id だけ（D-1165: 月全体をメモリに展開しない）。
fn verify_zip(path: &Path, inner_name: &str, ids: &[String]) -> Result<()> {
    let file = std::fs::File::open(path)
        .with_context(|| format!("open zip for verify: {}", path.display()))?;
    let mut archive = zip::ZipArchive::new(file)?;
    let entry = archive
        .by_name(inner_name)
        .with_context(|| format!("archive missing entry {inner_name}"))?;

    let mut zip_ids: HashSet<String> = HashSet::with_capacity(ids.len());
    let mut lines = 0usize;
    for line in std::io::BufReader::new(entry).lines() {
        let row: LlmLogRow =
            serde_json::from_str(&line?).context("archive line is not a valid LlmLogRow")?;
        zip_ids.insert(row.id);
        lines += 1;
    }

    if lines != ids.len() {
        bail!(
            "row count mismatch: zip has {}, db had {}",
            lines,
            ids.len()
        );
    }
    let db_ids: HashSet<&str> = ids.iter().map(String::as_str).collect();
    if db_ids.len() != zip_ids.len() || !zip_ids.iter().all(|id| db_ids.contains(id.as_str())) {
        bail!("id set mismatch between zip and db");
    }
    Ok(())
}

#[cfg(test)]
#[path = "llm_log_archive_tests.rs"]
mod tests;
