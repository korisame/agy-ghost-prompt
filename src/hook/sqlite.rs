use super::append_log;
use super::rpc::resolve_conversation_title_rpc;
use crate::ax;
use crate::state::{
    is_generic_window_title, known_title_for_conversation, load_state, normalize_title,
    title_belongs_to_other_conversation, titles_match_window,
};
use std::collections::HashMap;
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::fs;
use std::ptr;
use std::time::{Duration, SystemTime};


#[link(name = "sqlite3")]
extern "C" {
    fn sqlite3_open_v2(
        filename: *const c_char,
        pp_db: *mut *mut c_void,
        flags: c_int,
        z_vfs: *const c_char,
    ) -> c_int;
    fn sqlite3_close(db: *mut c_void) -> c_int;
    fn sqlite3_busy_timeout(db: *mut c_void, ms: c_int) -> c_int;
    fn sqlite3_prepare_v2(
        db: *mut c_void,
        z_sql: *const c_char,
        n_byte: c_int,
        pp_stmt: *mut *mut c_void,
        pz_tail: *mut *const c_char,
    ) -> c_int;
    fn sqlite3_bind_text(
        stmt: *mut c_void,
        idx: c_int,
        val: *const c_char,
        n: c_int,
        destructor: isize,
    ) -> c_int;
    fn sqlite3_step(stmt: *mut c_void) -> c_int;
    fn sqlite3_column_int(stmt: *mut c_void, col: c_int) -> c_int;
    fn sqlite3_column_text(stmt: *mut c_void, col: c_int) -> *const u8;
    fn sqlite3_finalize(stmt: *mut c_void) -> c_int;
}

const SQLITE_OK: c_int = 0;
const SQLITE_PERM: c_int = 3;
const SQLITE_BUSY: c_int = 5;
const SQLITE_LOCKED: c_int = 6;
const SQLITE_READONLY: c_int = 8;
const SQLITE_CANTOPEN: c_int = 14;
const SQLITE_ROW: c_int = 100;
const SQLITE_DONE: c_int = 101;
const SQLITE_OPEN_READONLY: c_int = 0x0000_0001;
const SQLITE_OPEN_READWRITE: c_int = 0x0000_0002;
const SQLITE_TRANSIENT: isize = -1;


pub struct ConversationMeta {
    pub title: Option<String>,
    pub project_id: String,
    pub workspace_uris: String,
}

fn col_str(stmt: *mut c_void, col: c_int) -> String {
    let p = unsafe { sqlite3_column_text(stmt, col) };
    if p.is_null() {
        String::new()
    } else {
        unsafe { CStr::from_ptr(p as *const c_char) }
            .to_string_lossy()
            .trim()
            .to_string()
    }
}

fn exec_pragma_query_only(db: *mut c_void) -> bool {
    let sql = CString::new("PRAGMA query_only = ON;").unwrap();
    let mut stmt: *mut c_void = ptr::null_mut();
    let prep = unsafe { sqlite3_prepare_v2(db, sql.as_ptr(), -1, &mut stmt, ptr::null_mut()) };
    if prep != SQLITE_OK || stmt.is_null() {
        return false;
    }
    let rc = unsafe { sqlite3_step(stmt) };
    unsafe { sqlite3_finalize(stmt) };
    rc == SQLITE_DONE || rc == SQLITE_OK
}

fn open_sqlite_with_timeout(
    db_path: &str,
    readwrite_query_only: bool,
    busy_timeout_ms: c_int,
) -> Result<*mut c_void, c_int> {
    let Ok(c_path) = CString::new(db_path) else {
        return Err(SQLITE_CANTOPEN);
    };
    let flags = if readwrite_query_only {
        SQLITE_OPEN_READWRITE
    } else {
        SQLITE_OPEN_READONLY
    };
    let mut db: *mut c_void = ptr::null_mut();
    let rc = unsafe { sqlite3_open_v2(c_path.as_ptr(), &mut db, flags, ptr::null()) };
    if rc != SQLITE_OK || db.is_null() {
        if !db.is_null() {
            unsafe { sqlite3_close(db) };
        }
        return Err(rc);
    }
    unsafe { sqlite3_busy_timeout(db, busy_timeout_ms) };
    if readwrite_query_only && !exec_pragma_query_only(db) {
        unsafe { sqlite3_close(db) };
        return Err(SQLITE_READONLY);
    }
    Ok(db)
}

fn open_sqlite(db_path: &str, readwrite_query_only: bool) -> Result<*mut c_void, c_int> {
    open_sqlite_with_timeout(db_path, readwrite_query_only, 1500)
}

/// Opens a SQLite database safely for read-only queries without triggering macOS `libsqlite3`
/// WAL `-shm`/`-wal` OSLog errors: tries `SQLITE_OPEN_READWRITE` + `PRAGMA query_only = ON`
/// first so WAL-mode databases can map `-shm` cleanly, falling back to `SQLITE_OPEN_READONLY`
/// only when the database or directory is read-only.
fn open_sqlite_readonly_safe(db_path: &str, busy_timeout_ms: c_int) -> Result<*mut c_void, c_int> {
    match open_sqlite_with_timeout(db_path, true, busy_timeout_ms) {
        Ok(db) => Ok(db),
        Err(rc) if rc == SQLITE_READONLY || rc == SQLITE_CANTOPEN || rc == SQLITE_PERM => {
            open_sqlite_with_timeout(db_path, false, busy_timeout_ms)
        }
        Err(rc) => Err(rc),
    }
}

fn query_sqlite_meta_once(
    db_path: &str,
    conversation_id: &str,
    readwrite_query_only: bool,
) -> Result<Option<ConversationMeta>, Result<(), c_int>> {
    let db = open_sqlite(db_path, readwrite_query_only).map_err(Err)?;

    let sql = CString::new(
        "SELECT nesting_depth, parent_conversation_id, title, project_id, workspace_uris FROM conversation_summaries WHERE conversation_id = ?1 LIMIT 1",
    )
    .unwrap();
    let mut stmt: *mut c_void = ptr::null_mut();
    let prep = unsafe { sqlite3_prepare_v2(db, sql.as_ptr(), -1, &mut stmt, ptr::null_mut()) };
    if prep != SQLITE_OK || stmt.is_null() {
        unsafe { sqlite3_close(db) };
        return Err(Err(prep));
    }

    let Ok(c_id) = CString::new(conversation_id) else {
        unsafe {
            sqlite3_finalize(stmt);
            sqlite3_close(db);
        }
        return Ok(None);
    };

    unsafe { sqlite3_bind_text(stmt, 1, c_id.as_ptr(), -1, SQLITE_TRANSIENT) };

    let step_rc = unsafe { sqlite3_step(stmt) };
    let result = if step_rc == SQLITE_ROW {
        let depth = unsafe { sqlite3_column_int(stmt, 0) };
        let parent = col_str(stmt, 1);
        let title = col_str(stmt, 2);
        let project_id = col_str(stmt, 3);
        let workspace_uris = col_str(stmt, 4);
        if depth > 0 || !parent.is_empty() {
            Err(Ok(()))
        } else {
            Ok(Some(ConversationMeta {
                title: if title.is_empty() { None } else { Some(title) },
                project_id,
                workspace_uris,
            }))
        }
    } else if step_rc == SQLITE_DONE {
        Ok(None)
    } else {
        Err(Err(step_rc))
    };

    unsafe {
        sqlite3_finalize(stmt);
        sqlite3_close(db);
    }
    result
}

fn query_sqlite_meta(db_path: &str, conversation_id: &str) -> Result<Option<ConversationMeta>, ()> {
    // Open WAL-mode DBs RW + PRAGMA query_only=ON first to avoid macOS libsqlite3 -wal OSLog errors;
    // fall back to SQLITE_OPEN_READONLY only if RW open fails on a read-only file/dir.
    let mut readwrite_query_only = true;
    let mut last_rc: Option<c_int> = None;

    for attempt in 0..3 {
        match query_sqlite_meta_once(db_path, conversation_id, readwrite_query_only) {
            Ok(meta) => return Ok(meta),
            Err(Ok(())) => return Err(()), // subagent
            Err(Err(rc)) => {
                last_rc = Some(rc);
                if (rc == SQLITE_READONLY || rc == SQLITE_CANTOPEN || rc == SQLITE_PERM)
                    && readwrite_query_only
                {
                    readwrite_query_only = false;
                    continue;
                }
                if rc == SQLITE_BUSY || rc == SQLITE_LOCKED {
                    std::thread::sleep(Duration::from_millis(120 * (attempt as u64 + 1)));
                    continue;
                }
                break;
            }
        }
    }

    if let Some(rc) = last_rc {
        append_log(&format!(
            "sqlite meta query failed (rc={}) for {}",
            rc, conversation_id
        ));
    }
    Ok(None)
}

fn conversation_summaries_db_path() -> Option<String> {
    let home = std::env::var("HOME").ok()?;
    let db_path = format!("{}/.gemini/antigravity/conversation_summaries.db", home);
    if std::path::Path::new(&db_path).exists() {
        Some(db_path)
    } else {
        None
    }
}

pub type DbFileStamp = (Option<(SystemTime, u64)>, Option<(SystemTime, u64)>);

fn file_stamp(path: &str) -> Option<(SystemTime, u64)> {
    let meta = fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

/// Returns `(db_stamp, wal_stamp)` for Antigravity's `conversation_summaries.db`
/// so callers can cache title-to-conversation_id lookups with zero idle SQLite I/O.
pub fn conversation_summaries_stamp() -> DbFileStamp {
    let Some(db_path) = conversation_summaries_db_path() else {
        return (None, None);
    };
    let wal_path = format!("{}-wal", db_path);
    (file_stamp(&db_path), file_stamp(&wal_path))
}

fn resolve_conversation_id_in_db_once(
    db_path: &str,
    window_title: &str,
    readwrite_query_only: bool,
) -> Result<Option<String>, c_int> {
    let norm_win = normalize_title(window_title);
    if norm_win.is_empty() {
        return Ok(None);
    }
    // Keep busy timeout tiny (50ms) since this runs as a UI fallback on title miss
    let db = open_sqlite_with_timeout(db_path, readwrite_query_only, 50)?;
    let sql = CString::new(
        "SELECT conversation_id, title FROM conversation_summaries \
         WHERE title != '' AND nesting_depth = 0 AND parent_conversation_id = '' \
         ORDER BY last_modified_time DESC LIMIT 500",
    )
    .unwrap();
    let mut stmt: *mut c_void = ptr::null_mut();
    let prep = unsafe { sqlite3_prepare_v2(db, sql.as_ptr(), -1, &mut stmt, ptr::null_mut()) };
    if prep != SQLITE_OK || stmt.is_null() {
        unsafe { sqlite3_close(db) };
        return Err(prep);
    }

    let mut exact_match: Option<String> = None;
    let mut fuzzy_match: Option<String> = None;
    let mut rc;
    loop {
        rc = unsafe { sqlite3_step(stmt) };
        if rc == SQLITE_ROW {
            let row_id = col_str(stmt, 0);
            let row_title = col_str(stmt, 1);
            if row_id.is_empty() || row_title.is_empty() {
                continue;
            }
            let norm_row = normalize_title(&row_title);
            if norm_row == norm_win {
                exact_match = Some(row_id);
                break;
            }
            if fuzzy_match.is_none() && titles_match_window(&norm_row, window_title) {
                fuzzy_match = Some(row_id);
            }
        } else {
            break;
        }
    }

    unsafe {
        sqlite3_finalize(stmt);
        sqlite3_close(db);
    }

    if rc == SQLITE_ROW || rc == SQLITE_DONE {
        Ok(exact_match.or(fuzzy_match))
    } else {
        Err(rc)
    }
}

pub fn resolve_conversation_id_in_db(
    db_path: &str,
    window_title: &str,
) -> Result<Option<String>, ()> {
    if is_generic_window_title(window_title) {
        return Ok(None);
    }
    match resolve_conversation_id_in_db_once(db_path, window_title, true) {
        Ok(val) => Ok(val),
        Err(rc) if rc == SQLITE_READONLY || rc == SQLITE_CANTOPEN || rc == SQLITE_PERM => {
            resolve_conversation_id_in_db_once(db_path, window_title, false).map_err(|_| ())
        }
        Err(_) => Err(()),
    }
}

/// Resolves the most recently modified top-level `conversation_id` whose current title
/// in Antigravity's `conversation_summaries.db` matches `window_title`.
/// Returns `Err(())` on transient SQLite contention so callers do not cache a miss.
pub fn resolve_conversation_id_for_window_title(
    window_title: &str,
) -> Result<Option<String>, ()> {
    if is_generic_window_title(window_title) {
        return Ok(None);
    }
    let Some(db_path) = conversation_summaries_db_path() else {
        return Ok(None);
    };
    resolve_conversation_id_in_db(&db_path, window_title)
}

/// Batch read-only lookup of live conversation titles from SQLite (single open + single query).
fn live_titles_for_conversations_in_db(db_path: &str, ids: &[&str]) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let mut unique: Vec<&str> = Vec::with_capacity(ids.len().min(64));
    for id in ids {
        if !id.is_empty() && !unique.contains(id) {
            unique.push(id);
            if unique.len() >= 64 {
                break;
            }
        }
    }
    if unique.is_empty() {
        return out;
    }
    let Ok(db) = open_sqlite_readonly_safe(db_path, 40) else {
        return out;
    };
    let placeholders: Vec<String> = (1..=unique.len()).map(|i| format!("?{}", i)).collect();
    let sql_str = format!(
        "SELECT conversation_id, title FROM conversation_summaries WHERE conversation_id IN ({})",
        placeholders.join(",")
    );
    let Ok(sql) = CString::new(sql_str) else {
        unsafe { sqlite3_close(db) };
        return out;
    };
    let mut stmt: *mut c_void = ptr::null_mut();
    if unsafe { sqlite3_prepare_v2(db, sql.as_ptr(), -1, &mut stmt, ptr::null_mut()) } != SQLITE_OK
        || stmt.is_null()
    {
        unsafe { sqlite3_close(db) };
        return out;
    }
    for (idx, id) in unique.iter().enumerate() {
        if let Ok(c_id) = CString::new(*id) {
            unsafe {
                sqlite3_bind_text(stmt, (idx + 1) as c_int, c_id.as_ptr(), -1, SQLITE_TRANSIENT);
            }
        }
    }
    while unsafe { sqlite3_step(stmt) } == SQLITE_ROW {
        let cid = col_str(stmt, 0);
        let t = col_str(stmt, 1);
        if !cid.is_empty() && !is_generic_window_title(&t) {
            out.insert(cid, t);
        }
    }
    unsafe {
        sqlite3_finalize(stmt);
        sqlite3_close(db);
    }
    out
}

pub fn live_titles_for_conversations_fast(ids: &[&str]) -> HashMap<String, String> {
    let Some(db_path) = conversation_summaries_db_path() else {
        return HashMap::new();
    };
    live_titles_for_conversations_in_db(&db_path, ids)
}

/// Fast read-only lookup of a conversation's latest live title from SQLite (for Ghost Dock display).
#[allow(dead_code)]
pub fn live_title_for_conversation_fast(conversation_id: &str) -> Option<String> {
    live_titles_for_conversations_fast(&[conversation_id]).remove(conversation_id)
}

/// Fast read-only set of top-level conversations currently marked `RUNNING` in SQLite.
/// Called ONLY when opening/refreshing Ghost Dock (never on an idle timer).
pub fn running_conversation_ids_fast() -> std::collections::HashSet<String> {
    let mut out = std::collections::HashSet::new();
    let Some(db_path) = conversation_summaries_db_path() else {
        return out;
    };
    let Ok(db) = open_sqlite_readonly_safe(&db_path, 40) else {
        return out;
    };
    let sql = CString::new(
        "SELECT conversation_id FROM conversation_summaries \
         WHERE nesting_depth = 0 AND parent_conversation_id = '' \
           AND status = 'CASCADE_RUN_STATUS_RUNNING' LIMIT 64",
    )
    .unwrap();
    let mut stmt: *mut c_void = ptr::null_mut();
    if unsafe { sqlite3_prepare_v2(db, sql.as_ptr(), -1, &mut stmt, ptr::null_mut()) } == SQLITE_OK
        && !stmt.is_null()
    {
        while unsafe { sqlite3_step(stmt) } == SQLITE_ROW {
            let cid = col_str(stmt, 0);
            if !cid.is_empty() {
                out.insert(cid);
            }
        }
        unsafe { sqlite3_finalize(stmt) };
    }
    unsafe { sqlite3_close(db) };
    out
}

fn sqlite_title_belongs_to_other_conversation_once(
    db_path: &str,
    window_title: &str,
    conversation_id: &str,
    readwrite_query_only: bool,
) -> Result<bool, c_int> {
    let db = open_sqlite(db_path, readwrite_query_only)?;
    let sql = CString::new(
        "SELECT conversation_id, title FROM conversation_summaries WHERE title != '' ORDER BY last_modified_time DESC LIMIT 120",
    )
    .unwrap();
    let mut stmt: *mut c_void = ptr::null_mut();
    let prep = unsafe { sqlite3_prepare_v2(db, sql.as_ptr(), -1, &mut stmt, ptr::null_mut()) };
    if prep != SQLITE_OK || stmt.is_null() {
        unsafe { sqlite3_close(db) };
        return Err(prep);
    }

    let mut matched_self = false;
    let mut matched_other = false;
    let mut rc;
    loop {
        rc = unsafe { sqlite3_step(stmt) };
        if rc == SQLITE_ROW {
            let row_id = col_str(stmt, 0);
            let row_title = col_str(stmt, 1);
            if titles_match_window(&normalize_title(&row_title), window_title) {
                if row_id == conversation_id {
                    matched_self = true;
                    break;
                } else {
                    matched_other = true;
                }
            }
        } else {
            break;
        }
    }

    unsafe {
        sqlite3_finalize(stmt);
        sqlite3_close(db);
    }

    if rc == SQLITE_ROW || rc == SQLITE_DONE {
        Ok(!matched_self && matched_other)
    } else {
        Err(rc)
    }
}

pub fn sqlite_title_belongs_to_other_conversation(
    db_path: &str,
    window_title: &str,
    conversation_id: &str,
) -> bool {
    if conversation_id.is_empty() || is_generic_window_title(window_title) {
        return false;
    }
    let mut rw = true;
    for attempt in 0..3 {
        match sqlite_title_belongs_to_other_conversation_once(db_path, window_title, conversation_id, rw)
        {
            Ok(val) => return val,
            Err(rc) if (rc == SQLITE_READONLY || rc == SQLITE_CANTOPEN || rc == SQLITE_PERM) && rw =>
            {
                rw = false;
            }
            Err(rc) if rc == SQLITE_BUSY || rc == SQLITE_LOCKED => {
                std::thread::sleep(Duration::from_millis(100 * (attempt as u64 + 1)));
            }
            Err(_) => break,
        }
    }
    false
}

pub fn resolve_conversation_meta_with_rpc(
    conversation_id: &str,
    ls_address: Option<&str>,
    csrf_token: Option<&str>,
) -> Result<Option<ConversationMeta>, ()> {
    if conversation_id.is_empty() {
        return Ok(None);
    }

    if let Some(db_path) = conversation_summaries_db_path() {
        match query_sqlite_meta(&db_path, conversation_id) {
            Err(()) => return Err(()),
            Ok(Some(meta)) if meta.title.is_some() => return Ok(Some(meta)),
            Ok(Some(mut meta)) => {
                // Row exists in SQLite but title is still empty (e.g. brand-new chat); try RPC
                if let Some(t) =
                    resolve_conversation_title_rpc(conversation_id, ls_address, csrf_token)?
                {
                    meta.title = Some(t);
                }
                return Ok(Some(meta));
            }
            Ok(None) => {}
        }
    }

    Ok(
        resolve_conversation_title_rpc(conversation_id, ls_address, csrf_token)?.map(|t| {
            ConversationMeta {
                title: Some(t),
                project_id: String::new(),
                workspace_uris: String::new(),
            }
        }),
    )
}

#[allow(dead_code)]
pub fn resolve_conversation_meta(conversation_id: &str) -> Result<Option<ConversationMeta>, ()> {
    resolve_conversation_meta_with_rpc(conversation_id, None, None)
}

/// Fetches the exact conversation title via Antigravity's local SQLite index (native libsqlite3 FFI,
/// immune to ~/.sqliterc and PATH) with fallback to the local Language Server RPC.
/// Returns `Err(())` if this is a child/subagent conversation that should be skipped.
pub fn resolve_conversation_title(conversation_id: &str) -> Result<Option<String>, ()> {
    Ok(resolve_conversation_meta_with_rpc(conversation_id, None, None)?.and_then(|m| m.title))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TitleResolution {
    Matched(String),
    UntitledActive,
    Subagent,
    UnsafeToSave,
}

/// Resolves a conversation's window title safely after generation finishes, ensuring a background
/// chat can NEVER overwrite an unrelated active window's suggestions if SQLite was busy or lagging.
/// Always checks SQLite post-generation first so renames that happen while generating are reflected immediately.
pub fn finalize_window_title(
    conversation_id: &str,
    pre_title: Option<String>,
    ls_address: Option<&str>,
    csrf_token: Option<&str>,
) -> TitleResolution {
    if let Some(db_path) = conversation_summaries_db_path() {
        match query_sqlite_meta(&db_path, conversation_id) {
            Err(()) => return TitleResolution::Subagent,
            Ok(Some(meta)) => {
                if let Some(t) = meta.title {
                    if !is_generic_window_title(&t) {
                        return TitleResolution::Matched(t);
                    }
                }
            }
            Ok(None) => {}
        }
    }

    if let Some(t) = pre_title {
        if !is_generic_window_title(&t) {
            return TitleResolution::Matched(t);
        }
    }

    // Fallback to Language Server RPC if SQLite has not flushed a brand-new chat title yet
    match resolve_conversation_title_rpc(conversation_id, ls_address, csrf_token) {
        Err(()) => return TitleResolution::Subagent,
        Ok(Some(t)) if !is_generic_window_title(&t) => return TitleResolution::Matched(t),
        Ok(_) => {}
    }

    let state = load_state();
    if let Some(known) = known_title_for_conversation(&state, conversation_id) {
        if !is_generic_window_title(&known) {
            return TitleResolution::Matched(known);
        }
    }

    let Some(active_info) = ax::get_active_window_info() else {
        return TitleResolution::UnsafeToSave;
    };
    if active_info.is_new_conversation || is_generic_window_title(&active_info.title) {
        return TitleResolution::UntitledActive;
    }
    if let Some(ref active_cid) = active_info.conversation_id {
        if active_cid == conversation_id {
            return TitleResolution::Matched(active_info.title);
        }
        append_log(&format!(
            "refused foreign active window {:?} (conv={}) for conversation {}",
            active_info.title, active_cid, conversation_id
        ));
        return TitleResolution::UnsafeToSave;
    }

    let active_title = active_info.title;
    let owned_by_other = title_belongs_to_other_conversation(&state, &active_title, conversation_id)
        || conversation_summaries_db_path()
            .map(|db| sqlite_title_belongs_to_other_conversation(&db, &active_title, conversation_id))
            .unwrap_or(false);

    if owned_by_other {
        append_log(&format!(
            "refused foreign active window title {:?} for conversation {}",
            active_title, conversation_id
        ));
        return TitleResolution::UnsafeToSave;
    }

    TitleResolution::Matched(active_title)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::now_secs;

    #[test]
    fn sqlite_wal_meta_and_foreign_title_guard() {
        const SQLITE_OPEN_CREATE: c_int = 0x0000_0004;
        let path = std::env::temp_dir().join(format!(
            "agy-ghost-prompt-test-{}-{}.db",
            std::process::id(),
            now_secs()
        ));
        let path_str = path.to_string_lossy().into_owned();
        let c_path = CString::new(path_str.as_str()).unwrap();
        let mut db: *mut c_void = ptr::null_mut();
        let rc = unsafe {
            sqlite3_open_v2(
                c_path.as_ptr(),
                &mut db,
                SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE,
                ptr::null(),
            )
        };
        assert_eq!(rc, SQLITE_OK);

        let statements = [
            "PRAGMA journal_mode = WAL;",
            "CREATE TABLE conversation_summaries (conversation_id text PRIMARY KEY, title text NOT NULL DEFAULT '', nesting_depth integer NOT NULL DEFAULT 0, parent_conversation_id text NOT NULL DEFAULT '', project_id text NOT NULL DEFAULT '', workspace_uris text NOT NULL DEFAULT '', last_modified_time text NOT NULL DEFAULT '');",
            "INSERT INTO conversation_summaries VALUES ('conv-a', 'Ghost prompt', 0, '', '', '', '2026-12-02 11:00:00');",
            "INSERT INTO conversation_summaries VALUES ('conv-a2', 'Ghost prompt extended notes', 0, '', '', '', '2026-12-02 12:00:00');",
            "INSERT INTO conversation_summaries VALUES ('conv-b', 'Analisi B2B Graziella Pontevecchio', 0, '', '', '', '2026-12-02 10:00:00');",
            "INSERT INTO conversation_summaries VALUES ('sub-1', 'Ghost prompt', 1, 'conv-a', '', '', '2026-12-02 13:00:00');",
        ];
        for sql in statements {
            let c_sql = CString::new(sql).unwrap();
            let mut stmt: *mut c_void = ptr::null_mut();
            assert_eq!(
                unsafe { sqlite3_prepare_v2(db, c_sql.as_ptr(), -1, &mut stmt, ptr::null_mut()) },
                SQLITE_OK
            );
            let step = unsafe { sqlite3_step(stmt) };
            assert!(step == SQLITE_DONE || step == SQLITE_ROW);
            unsafe { sqlite3_finalize(stmt) };
        }
        unsafe { sqlite3_close(db) };

        let meta_a = query_sqlite_meta(&path_str, "conv-a").unwrap().unwrap();
        assert_eq!(meta_a.title.as_deref(), Some("Ghost prompt"));
        assert!(query_sqlite_meta(&path_str, "sub-1").is_err());
        assert!(query_sqlite_meta(&path_str, "missing").unwrap().is_none());

        assert!(sqlite_title_belongs_to_other_conversation(
            &path_str,
            "Analisi B2B Graziella Pon...",
            "conv-a"
        ));
        assert!(!sqlite_title_belongs_to_other_conversation(
            &path_str,
            "Analisi B2B Graziella Pon...",
            "conv-b"
        ));
        assert!(!sqlite_title_belongs_to_other_conversation(
            &path_str,
            "New Conversation",
            "conv-a"
        ));

        // Exact normalized title match wins over newer prefix-only match and ignores newer subagents
        assert_eq!(
            resolve_conversation_id_in_db(&path_str, "Ghost prompt - Outside of...").unwrap(),
            Some("conv-a".to_string())
        );
        // Truncated Antigravity header still resolves cleanly
        assert_eq!(
            resolve_conversation_id_in_db(&path_str, "Analisi B2B Graziella Pon...").unwrap(),
            Some("conv-b".to_string())
        );
        // Generic titles never resolve
        assert_eq!(
            resolve_conversation_id_in_db(&path_str, "New Conversation").unwrap(),
            None
        );

        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(format!("{}-wal", path_str));
        let _ = fs::remove_file(format!("{}-shm", path_str));
    }

    #[test]
    fn sqlite_readonly_safe_enforces_query_only_and_falls_back_on_readonly_file() {
        use std::os::unix::fs::PermissionsExt;
        const SQLITE_OPEN_CREATE: c_int = 0x0000_0004;

        let path = std::env::temp_dir().join(format!(
            "agy-ghost-wal-ro-test-{}-{}.db",
            std::process::id(),
            now_secs()
        ));
        let path_str = path.to_string_lossy().into_owned();
        let c_path = CString::new(path_str.as_str()).unwrap();
        let mut db: *mut c_void = ptr::null_mut();
        assert_eq!(
            unsafe {
                sqlite3_open_v2(
                    c_path.as_ptr(),
                    &mut db,
                    SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE,
                    ptr::null(),
                )
            },
            SQLITE_OK
        );
        for sql in [
            "PRAGMA journal_mode = WAL;",
            "CREATE TABLE conversation_summaries (conversation_id text PRIMARY KEY, title text NOT NULL DEFAULT '', nesting_depth integer NOT NULL DEFAULT 0, parent_conversation_id text NOT NULL DEFAULT '', project_id text NOT NULL DEFAULT '', workspace_uris text NOT NULL DEFAULT '', last_modified_time text NOT NULL DEFAULT '');",
            "INSERT INTO conversation_summaries VALUES ('conv-1', 'WAL Test', 0, '', '', '', '2026-12-16 12:00:00');",
        ] {
            let c_sql = CString::new(sql).unwrap();
            let mut stmt: *mut c_void = ptr::null_mut();
            assert_eq!(
                unsafe { sqlite3_prepare_v2(db, c_sql.as_ptr(), -1, &mut stmt, ptr::null_mut()) },
                SQLITE_OK
            );
            let step = unsafe { sqlite3_step(stmt) };
            assert!(step == SQLITE_DONE || step == SQLITE_ROW);
            unsafe { sqlite3_finalize(stmt) };
        }
        unsafe { sqlite3_close(db) };

        // Remove -shm to mimic post-checkpoint WAL state; RW+query_only must succeed cleanly
        let _ = fs::remove_file(format!("{}-shm", path_str));
        let ro_db = open_sqlite_readonly_safe(&path_str, 200).expect("open WAL db");
        let write_sql =
            CString::new("INSERT INTO conversation_summaries VALUES ('conv-2','X',0,'','','','')")
                .unwrap();
        let mut stmt: *mut c_void = ptr::null_mut();
        let prep = unsafe { sqlite3_prepare_v2(ro_db, write_sql.as_ptr(), -1, &mut stmt, ptr::null_mut()) };
        if prep == SQLITE_OK && !stmt.is_null() {
            let step_rc = unsafe { sqlite3_step(stmt) };
            unsafe { sqlite3_finalize(stmt) };
            assert_eq!(step_rc, SQLITE_READONLY, "PRAGMA query_only=ON must block writes");
        } else {
            assert_eq!(prep, SQLITE_READONLY, "PRAGMA query_only=ON must block writes");
        }
        unsafe { sqlite3_close(ro_db) };

        // Switch to rollback journal and chmod 0444 to test fallback to SQLITE_OPEN_READONLY
        let mut db2: *mut c_void = ptr::null_mut();
        assert_eq!(
            unsafe { sqlite3_open_v2(c_path.as_ptr(), &mut db2, SQLITE_OPEN_READWRITE, ptr::null()) },
            SQLITE_OK
        );
        let c_del = CString::new("PRAGMA journal_mode = DELETE;").unwrap();
        let mut stmt2: *mut c_void = ptr::null_mut();
        assert_eq!(
            unsafe { sqlite3_prepare_v2(db2, c_del.as_ptr(), -1, &mut stmt2, ptr::null_mut()) },
            SQLITE_OK
        );
        let _ = unsafe { sqlite3_step(stmt2) };
        unsafe {
            sqlite3_finalize(stmt2);
            sqlite3_close(db2);
        }
        let _ = fs::remove_file(format!("{}-wal", path_str));
        let _ = fs::remove_file(format!("{}-shm", path_str));
        fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).unwrap();

        let meta = query_sqlite_meta(&path_str, "conv-1").unwrap().unwrap();
        assert_eq!(meta.title.as_deref(), Some("WAL Test"));
        assert_eq!(
            resolve_conversation_id_in_db(&path_str, "WAL Test").unwrap(),
            Some("conv-1".to_string())
        );

        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o644));
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(format!("{}-wal", path_str));
        let _ = fs::remove_file(format!("{}-shm", path_str));
    }

    #[test]
    fn batch_live_titles_query_resolves_multiple_conversations_in_one_open() {
        let path = std::env::temp_dir().join(format!(
            "agy-ghost-batch-titles-{}-{}.db",
            std::process::id(),
            now_secs()
        ));
        let path_str = path.to_string_lossy().into_owned();
        let c_path = CString::new(path_str.as_str()).unwrap();
        let mut db: *mut c_void = ptr::null_mut();
        assert_eq!(
            unsafe {
                sqlite3_open_v2(
                    c_path.as_ptr(),
                    &mut db,
                    SQLITE_OPEN_READWRITE | 0x0000_0004,
                    ptr::null(),
                )
            },
            SQLITE_OK
        );
        for stmt_sql in [
            "CREATE TABLE conversation_summaries (conversation_id TEXT PRIMARY KEY, title TEXT);",
            "INSERT INTO conversation_summaries VALUES ('c1', 'Alpha Chat');",
            "INSERT INTO conversation_summaries VALUES ('c2', 'Beta Chat');",
            "INSERT INTO conversation_summaries VALUES ('c3', 'New Conversation');",
        ] {
            let c_sql = CString::new(stmt_sql).unwrap();
            let mut stmt: *mut c_void = ptr::null_mut();
            assert_eq!(
                unsafe { sqlite3_prepare_v2(db, c_sql.as_ptr(), -1, &mut stmt, ptr::null_mut()) },
                SQLITE_OK
            );
            assert_eq!(unsafe { sqlite3_step(stmt) }, SQLITE_DONE);
            unsafe { sqlite3_finalize(stmt) };
        }
        unsafe { sqlite3_close(db) };

        let got = live_titles_for_conversations_in_db(&path_str, &["c1", "c2", "c3", "c1", ""]);
        assert_eq!(got.len(), 2);
        assert_eq!(got.get("c1").map(String::as_str), Some("Alpha Chat"));
        assert_eq!(got.get("c2").map(String::as_str), Some("Beta Chat"));
        assert!(!got.contains_key("c3"));

        let _ = fs::remove_file(&path);
    }

}
