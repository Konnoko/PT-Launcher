use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::Path;

use base64::engine::general_purpose::STANDARD as BASE64_STD;
use base64::Engine;
use rusqlite::types::Value as SqlValue;
use rusqlite::{params_from_iter, Connection};
use serde::Deserialize;

use crate::config::DatabaseConfig;
#[cfg(windows)]
use crate::network::hidden_cmd;

pub const ALL_DATABASES: &[&str] = &[
    "GameDB",
    "ItemDB",
    "SkillDB",
    "SkillDBNew",
    "EventDB",
    "ServerDB",
    "ClanDB",
    "ChatDB",
    "UserDB",
    "LogDB",
];

#[derive(Deserialize)]
struct ExportColumn {
    name: String,
    dtype: String,
    is_identity: bool,
    is_pk: bool,
}

#[derive(Deserialize)]
#[serde(tag = "t")]
enum ExportRecord {
    #[serde(rename = "info")]
    Info {
        msg: String,
    },
    #[serde(rename = "table")]
    Table {
        db: String,
        table: String,
        columns: Vec<ExportColumn>,
    },
    #[serde(rename = "row")]
    Row {
        values: Vec<serde_json::Value>,
    },
    #[serde(rename = "skip_db")]
    SkipDb {
        db: String,
        reason: String,
    },
    #[serde(rename = "done")]
    Done {
        #[allow(dead_code)]
        tables: usize,
        #[allow(dead_code)]
        rows: usize,
    },
}

fn sql_quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn map_mssql_type_to_sqlite(dtype: &str) -> &'static str {
    let d = dtype.to_ascii_lowercase();
    if d.contains("int") || d == "bit" {
        "INTEGER"
    } else if d.contains("real")
        || d.contains("float")
        || d.contains("decimal")
        || d.contains("numeric")
        || d.contains("money")
    {
        "REAL"
    } else if d.contains("binary") || d == "image" || d == "timestamp" || d == "rowversion" {
        "BLOB"
    } else {
        "TEXT COLLATE NOCASE"
    }
}

fn json_to_sqlite_value(v: serde_json::Value, is_blob: bool) -> SqlValue {
    match v {
        serde_json::Value::Null => SqlValue::Null,
        serde_json::Value::Bool(b) => SqlValue::Integer(if b { 1 } else { 0 }),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                SqlValue::Integer(i)
            } else if let Some(u) = n.as_u64() {
                SqlValue::Integer(u as i64)
            } else if let Some(f) = n.as_f64() {
                SqlValue::Real(f)
            } else {
                SqlValue::Null
            }
        }
        serde_json::Value::String(s) => {
            if is_blob {
                if let Ok(bytes) = BASE64_STD.decode(&s) {
                    SqlValue::Blob(bytes)
                } else {
                    SqlValue::Blob(s.into_bytes())
                }
            } else {
                SqlValue::Text(s)
            }
        }
        other => SqlValue::Text(other.to_string()),
    }
}

fn build_create_table_sql(table: &str, columns: &[ExportColumn]) -> String {
    let ident_count = columns.iter().filter(|c| c.is_identity).count();
    let pk_cols: Vec<&ExportColumn> = columns.iter().filter(|c| c.is_pk).collect();
    let mut defs: Vec<String> = Vec::with_capacity(columns.len() + 1);

    for c in columns {
        let qname = sql_quote_ident(&c.name);
        if c.is_identity && ident_count == 1 && pk_cols.len() <= 1 {
            defs.push(format!("{qname} INTEGER PRIMARY KEY AUTOINCREMENT"));
        } else {
            let stype = map_mssql_type_to_sqlite(&c.dtype);
            defs.push(format!("{qname} {stype}"));
        }
    }

    if ident_count != 1 && !pk_cols.is_empty() {
        let pk_list: Vec<String> = pk_cols.iter().map(|c| sql_quote_ident(&c.name)).collect();
        defs.push(format!("PRIMARY KEY ({})", pk_list.join(", ")));
    }

    format!(
        "CREATE TABLE IF NOT EXISTS {} ({});",
        sql_quote_ident(table),
        defs.join(", ")
    )
}

fn ensure_known_missing_columns(conn: &Connection) {
    // Eliminates legacy `SQLSTATE: 42S22` warnings in PristonTale-EU
    let has_ranking: bool = conn
        .prepare("PRAGMA table_info(\"CharacterInfo\")")
        .and_then(|mut s| {
            let rows = s.query_map([], |r| r.get::<_, String>(1))?;
            Ok(rows
                .filter_map(|r| r.ok())
                .any(|n| n.eq_ignore_ascii_case("Ranking")))
        })
        .unwrap_or(true);
    if !has_ranking {
        let _ = conn.execute(
            "ALTER TABLE \"CharacterInfo\" ADD COLUMN \"Ranking\" INTEGER DEFAULT 0;",
            [],
        );
    }
}

/// Migrates all SQL Server databases into a single portable SQLite file (`priston.db`).
/// Streams data via PowerShell `System.Data.SqlClient` to a temp NDJSON file, then imports
/// with bundled `rusqlite` so no external `sqlite3.exe` is ever needed.
/// Auto-detects working SQL Server host/auth if `server.ini` differs, and refuses to overwrite
/// `priston.db` when 0 tables (or no `UserInfo` table) are exported.
#[cfg(windows)]
pub fn migrate_mssql_to_sqlite<F>(
    db: &DatabaseConfig,
    target_path: &Path,
    mut log: F,
) -> Result<String, String>
where
    F: FnMut(String),
{
    if let Some(parent) = target_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("No se pudo crear {}: {e}", parent.display()))?;
    }

    let tmp_ndjson = target_path.with_extension("export.ndjson");
    let tmp_db = target_path.with_extension("db.tmp");
    let _ = fs::remove_file(&tmp_ndjson);
    let _ = fs::remove_file(&tmp_db);

    let payload = serde_json::json!({
        "server": db.server.trim(),
        "sql_user": db.user.trim(),
        "sql_pass": db.password,
        "databases": ALL_DATABASES,
        "out_file": tmp_ndjson.to_string_lossy().to_string(),
    });
    let payload_json = serde_json::to_string(&payload)
        .map_err(|e| format!("Error preparando migración: {e}"))?;

    log(format!(
        "Exportando tablas y datos desde SQL Server (host '{}', usuario '{}')...",
        db.server.trim(),
        if db.user.trim().is_empty() {
            "Windows Auth"
        } else {
            db.user.trim()
        }
    ));

    const EXPORT_PS: &str = r#"
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8
$p = $env:PT_MIGRATE_PAYLOAD | ConvertFrom-Json
Add-Type -AssemblyName System.Data
$utf8NoBom = New-Object System.Text.UTF8Encoding($false)
$inv = [System.Globalization.CultureInfo]::InvariantCulture

function Escape-JsonStr($val) {
    if ($null -eq $val) { return '""' }
    $s = [string]$val
    $s = $s.Replace("\", "\\").Replace('"', '\"').Replace("`r", "\r").Replace("`n", "\n").Replace("`t", "\t").Replace("`b", "\b").Replace("`f", "\f")
    if ($s -match '[\x00-\x1F]') {
        $sb = New-Object System.Text.StringBuilder ($s.Length + 8)
        foreach ($ch in $s.ToCharArray()) {
            $c = [int]$ch
            if ($c -lt 32) {
                [void]$sb.AppendFormat("\u{0:x4}", $c)
            } else {
                [void]$sb.Append($ch)
            }
        }
        $s = $sb.ToString()
    }
    return '"' + $s + '"'
}

function Format-JsonVal($raw, $dt) {
    if ($null -eq $raw -or [DBNull]::Value.Equals($raw)) { return "null" }
    if ($raw -is [byte[]]) {
        return '"' + [Convert]::ToBase64String($raw) + '"'
    }
    if ($raw -is [DateTime]) {
        return '"' + $raw.ToString("yyyy-MM-dd HH:mm:ss", $inv) + '"'
    }
    if ($raw -is [DateTimeOffset]) {
        return '"' + $raw.DateTime.ToString("yyyy-MM-dd HH:mm:ss", $inv) + '"'
    }
    if ($raw -is [bool]) {
        if ($raw) { return "1" } else { return "0" }
    }
    if ($raw -is [byte] -or $raw -is [sbyte] -or $raw -is [int16] -or $raw -is [uint16] -or $raw -is [int32] -or $raw -is [uint32] -or $raw -is [int64]) {
        return ([long]$raw).ToString($inv)
    }
    if ($raw -is [uint64]) {
        return ([uint64]$raw).ToString($inv)
    }
    if ($raw -is [single] -or $raw -is [double] -or $raw -is [decimal]) {
        $d = [double]$raw
        if ([double]::IsNaN($d) -or [double]::IsInfinity($d)) { return "null" }
        return $d.ToString("R", $inv)
    }
    if ($dt -match "decimal|numeric|money") {
        $d = [double]$raw
        if ([double]::IsNaN($d) -or [double]::IsInfinity($d)) { return "null" }
        return $d.ToString("R", $inv)
    }
    return (Escape-JsonStr ([string]$raw))
}

function Build-ConnStr($srv, $dbName, $useIntegrated, $user, $pass) {
    $csb = New-Object System.Data.SqlClient.SqlConnectionStringBuilder
    $csb["Server"] = [string]$srv
    $csb["Database"] = [string]$dbName
    $csb["TrustServerCertificate"] = $true
    $csb["Connect Timeout"] = 4
    if ($useIntegrated) {
        $csb["Integrated Security"] = $true
    } else {
        $csb["Integrated Security"] = $false
        $csb["User ID"] = [string]$user
        $csb["Password"] = [string]$pass
    }
    return $csb.ConnectionString
}

$sw = New-Object System.IO.StreamWriter([string]$p.out_file, $false, $utf8NoBom)
$totalTables = 0
$totalRows = 0

try {
    $srvList = New-Object System.Collections.Generic.List[string]
    $primarySrv = ([string]$p.server).Trim()
    if (-not [string]::IsNullOrWhiteSpace($primarySrv)) { $srvList.Add($primarySrv) }
    foreach ($alt in @(".\SQLEXPRESS", "(local)\SQLEXPRESS", "localhost\SQLEXPRESS", "(local)", "localhost", "127.0.0.1")) {
        if (-not ($srvList -contains $alt)) { $srvList.Add($alt) }
    }

    $hasSqlUser = -not [string]::IsNullOrWhiteSpace([string]$p.sql_user)
    $selectedSrv = $null
    $selectedIntegrated = $true
    $lastConnErr = ""

    foreach ($srv in $srvList) {
        $authModes = @()
        if ($hasSqlUser) {
            $authModes = @($false, $true)
        } else {
            $authModes = @($true)
        }
        foreach ($useInt in $authModes) {
            $testConn = New-Object System.Data.SqlClient.SqlConnection (Build-ConnStr $srv "UserDB" $useInt $p.sql_user $p.sql_pass)
            try {
                $testConn.Open()
                $testConn.Close()
                $selectedSrv = $srv
                $selectedIntegrated = $useInt
                break
            } catch {
                $lastConnErr = "[$srv | integrated=$useInt] $($_.Exception.Message)"
                try { $testConn.Close() } catch {}
            }
        }
        if ($selectedSrv -ne $null) { break }
    }

    if ($selectedSrv -eq $null) {
        Write-Output "ERR:No se pudo conectar a SQL Server (UserDB). Ultimo error: $lastConnErr"
        exit 2
    }

    $authLabel = $(if ($selectedIntegrated) { "Windows Auth" } else { "usuario '$($p.sql_user)'" })
    $infoMsg = "Conectado a SQL Server '$selectedSrv' ($authLabel)."
    $sw.WriteLine('{"t":"info","msg":' + (Escape-JsonStr $infoMsg) + '}')

    foreach ($dbName in $p.databases) {
        $conn = New-Object System.Data.SqlClient.SqlConnection (Build-ConnStr $selectedSrv $dbName $selectedIntegrated $p.sql_user $p.sql_pass)
        try {
            $conn.Open()
        } catch {
            $sw.WriteLine('{"t":"skip_db","db":' + (Escape-JsonStr $dbName) + ',"reason":' + (Escape-JsonStr $_.Exception.Message) + '}')
            continue
        }
        try {
            $schemas = New-Object System.Collections.Generic.List[string]
            $tableNames = New-Object System.Collections.Generic.List[string]
            $tblCmd = $conn.CreateCommand()
            $tblCmd.CommandText = "SELECT s.name AS SCH, t.name AS TBL FROM sys.tables t INNER JOIN sys.schemas s ON t.schema_id = s.schema_id WHERE t.is_ms_shipped = 0 ORDER BY s.name, t.name"
            $tr = $tblCmd.ExecuteReader()
            while ($tr.Read()) {
                $schemas.Add([string]$tr[0])
                $tableNames.Add([string]$tr[1])
            }
            $tr.Close()

            for ($ti = 0; $ti -lt $tableNames.Count; $ti++) {
                $sch = $schemas[$ti]
                $tbl = $tableNames[$ti]

                $pkCmd = $conn.CreateCommand()
                $pkCmd.CommandText = @"
SELECT k.COLUMN_NAME
FROM INFORMATION_SCHEMA.TABLE_CONSTRAINTS t
JOIN INFORMATION_SCHEMA.KEY_COLUMN_USAGE k
  ON t.CONSTRAINT_NAME = k.CONSTRAINT_NAME AND t.TABLE_SCHEMA = k.TABLE_SCHEMA AND t.TABLE_NAME = k.TABLE_NAME
WHERE t.CONSTRAINT_TYPE = 'PRIMARY KEY' AND t.TABLE_SCHEMA = @sch AND t.TABLE_NAME = @tbl
"@
                [void]$pkCmd.Parameters.AddWithValue("@sch", $sch)
                [void]$pkCmd.Parameters.AddWithValue("@tbl", $tbl)
                $pks = New-Object 'System.Collections.Generic.HashSet[string]' ([System.StringComparer]::OrdinalIgnoreCase)
                $pkr = $pkCmd.ExecuteReader()
                while ($pkr.Read()) { [void]$pks.Add([string]$pkr[0]) }
                $pkr.Close()

                $colCmd = $conn.CreateCommand()
                $colCmd.CommandText = @"
SELECT c.name AS COLUMN_NAME,
       ty.name AS DATA_TYPE,
       CAST(c.is_identity AS int) AS IS_IDENT
FROM sys.columns c
INNER JOIN sys.tables tb ON c.object_id = tb.object_id
INNER JOIN sys.schemas sc ON tb.schema_id = sc.schema_id
INNER JOIN sys.types ty ON c.user_type_id = ty.user_type_id
WHERE sc.name = @sch AND tb.name = @tbl
ORDER BY c.column_id
"@
                [void]$colCmd.Parameters.AddWithValue("@sch", $sch)
                [void]$colCmd.Parameters.AddWithValue("@tbl", $tbl)
                $colJsons = New-Object System.Collections.Generic.List[string]
                $colTypes = New-Object System.Collections.Generic.List[string]
                $cr = $colCmd.ExecuteReader()
                while ($cr.Read()) {
                    $cname = [string]$cr[0]
                    $dtype = ([string]$cr[1]).ToLowerInvariant()
                    $isIdentStr = $(if (([int]$cr[2]) -eq 1) { "true" } else { "false" })
                    $isPkStr = $(if ($pks.Contains($cname)) { "true" } else { "false" })
                    $colJsons.Add('{"name":' + (Escape-JsonStr $cname) + ',"dtype":' + (Escape-JsonStr $dtype) + ',"is_identity":' + $isIdentStr + ',"is_pk":' + $isPkStr + '}')
                    $colTypes.Add($dtype)
                }
                $cr.Close()
                if ($colJsons.Count -eq 0) { continue }

                $header = '{"t":"table","db":' + (Escape-JsonStr $dbName) + ',"table":' + (Escape-JsonStr $tbl) + ',"columns":[' + ($colJsons -join ',') + ']}'
                $sw.WriteLine($header)
                $totalTables++

                $sel = $conn.CreateCommand()
                $escSch = $sch.Replace("]", "]]")
                $escTbl = $tbl.Replace("]", "]]")
                $sel.CommandText = "SELECT * FROM [$escSch].[$escTbl]"
                $sel.CommandTimeout = 120
                $rdr = $sel.ExecuteReader()
                $fc = $rdr.FieldCount
                $rowSb = New-Object System.Text.StringBuilder 256
                while ($rdr.Read()) {
                    [void]$rowSb.Clear()
                    [void]$rowSb.Append('{"t":"row","values":[')
                    for ($i = 0; $i -lt $fc; $i++) {
                        if ($i -gt 0) { [void]$rowSb.Append(',') }
                        if ($rdr.IsDBNull($i)) {
                            [void]$rowSb.Append("null")
                        } else {
                            [void]$rowSb.Append((Format-JsonVal $rdr.GetValue($i) $colTypes[$i]))
                        }
                    }
                    [void]$rowSb.Append(']}')
                    $sw.WriteLine($rowSb.ToString())
                    $totalRows++
                }
                $rdr.Close()
            }
        } finally {
            $conn.Close()
        }
    }
    $sw.WriteLine('{"t":"done","tables":' + $totalTables + ',"rows":' + $totalRows + '}')
} finally {
    $sw.Close()
}
Write-Output "OK"
"#;

    let output = hidden_cmd("powershell")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            EXPORT_PS,
        ])
        .env("PT_MIGRATE_PAYLOAD", &payload_json)
        .output()
        .map_err(|e| format!("No se pudo ejecutar PowerShell para exportar SQL Server: {e}"))?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() || !stdout.lines().any(|l| l.trim() == "OK") {
        let _ = fs::remove_file(&tmp_ndjson);
        let detail = if let Some(msg) = stdout.lines().find_map(|l| l.trim().strip_prefix("ERR:")) {
            msg.trim().to_string()
        } else if !stderr.trim().is_empty() {
            stderr.trim().to_string()
        } else {
            stdout.trim().to_string()
        };
        return Err(format!("Error exportando SQL Server: {detail}"));
    }

    log("Importando datos en priston.db (SQLite)...".to_string());

    let mut conn = Connection::open(&tmp_db)
        .map_err(|e| format!("No se pudo crear SQLite {}: {e}", tmp_db.display()))?;
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = OFF;
         PRAGMA foreign_keys = OFF;
         PRAGMA temp_store = MEMORY;",
    )
    .map_err(|e| format!("Error configurando SQLite: {e}"))?;

    let file = File::open(&tmp_ndjson)
        .map_err(|e| format!("No se pudo leer archivo temporal de exportación: {e}"))?;
    let reader = BufReader::new(file);

    let mut seen_tables: HashSet<String> = HashSet::new();
    let mut skip_reasons: Vec<String> = Vec::new();
    let mut imported_tables = 0usize;
    let mut imported_rows = 0usize;
    let mut current_insert_sql: Option<String> = None;
    let mut current_blob_flags: Vec<bool> = Vec::new();
    let mut skip_current_table = false;

    let tx = conn
        .transaction()
        .map_err(|e| format!("Error iniciando transacción SQLite: {e}"))?;

    for line_res in reader.lines() {
        let line = line_res.map_err(|e| format!("Error leyendo línea NDJSON: {e}"))?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let rec: ExportRecord = serde_json::from_str(trimmed)
            .map_err(|e| format!("Error parseando NDJSON: {e}"))?;
        match rec {
            ExportRecord::Info { msg } => {
                log(msg);
            }
            ExportRecord::SkipDb { db, reason } => {
                log(format!("Omitida BD '{db}': {reason}"));
                if skip_reasons.len() < 3 {
                    skip_reasons.push(format!("{db}: {reason}"));
                }
                skip_current_table = true;
            }
            ExportRecord::Table { db, table, columns } => {
                let key = table.to_ascii_lowercase();
                if seen_tables.contains(&key) {
                    log(format!("Tabla duplicada omitida: {db}.{table}"));
                    skip_current_table = true;
                    current_insert_sql = None;
                    current_blob_flags.clear();
                    continue;
                }
                seen_tables.insert(key);
                skip_current_table = false;

                let create_sql = build_create_table_sql(&table, &columns);
                tx.execute_batch(&create_sql)
                    .map_err(|e| format!("Error creando tabla {db}.{table}: {e}"))?;

                let qcols: Vec<String> = columns.iter().map(|c| sql_quote_ident(&c.name)).collect();
                let placeholders: Vec<&str> = vec!["?"; columns.len()];
                current_insert_sql = Some(format!(
                    "INSERT INTO {} ({}) VALUES ({});",
                    sql_quote_ident(&table),
                    qcols.join(", "),
                    placeholders.join(", ")
                ));
                current_blob_flags = columns
                    .iter()
                    .map(|c| map_mssql_type_to_sqlite(&c.dtype) == "BLOB")
                    .collect();
                imported_tables += 1;
            }
            ExportRecord::Row { values } => {
                if skip_current_table {
                    continue;
                }
                if let Some(ref ins_sql) = current_insert_sql {
                    let mut sql_vals: Vec<SqlValue> = Vec::with_capacity(values.len());
                    for (idx, v) in values.into_iter().enumerate() {
                        let is_blob = current_blob_flags.get(idx).copied().unwrap_or(false);
                        sql_vals.push(json_to_sqlite_value(v, is_blob));
                    }
                    let mut stmt = tx
                        .prepare_cached(ins_sql)
                        .map_err(|e| format!("Error preparando INSERT: {e}"))?;
                    stmt.execute(params_from_iter(sql_vals))
                        .map_err(|e| format!("Error insertando fila: {e}"))?;
                    imported_rows += 1;
                }
            }
            ExportRecord::Done { .. } => {}
        }
    }

    let has_userinfo = seen_tables.contains("userinfo");
    if imported_tables == 0 || !has_userinfo {
        drop(tx);
        drop(conn);
        let _ = fs::remove_file(&tmp_db);
        let _ = fs::remove_file(&tmp_ndjson);
        let reasons = if skip_reasons.is_empty() {
            "No se encontraron tablas en las bases de datos de SQL Server.".to_string()
        } else {
            skip_reasons.join(" | ")
        };
        return Err(format!(
            "Migración cancelada (tablas: {imported_tables}, UserInfo: {has_userinfo}). Detalle: {reasons}"
        ));
    }

    ensure_known_missing_columns(&tx);

    tx.commit()
        .map_err(|e| format!("Error confirmando transacción SQLite: {e}"))?;
    let _ = conn.execute_batch("PRAGMA synchronous = NORMAL; VACUUM;");
    drop(conn);

    if target_path.exists() {
        let backup = target_path.with_extension("db.bak");
        let _ = fs::remove_file(&backup);
        fs::rename(target_path, &backup).map_err(|_| {
            "priston.db está en uso. Detén LoginServer/GameServer antes de migrar.".to_string()
        })?;
    }
    let wal_path = target_path.with_extension("db-wal");
    let shm_path = target_path.with_extension("db-shm");
    let _ = fs::remove_file(&wal_path);
    let _ = fs::remove_file(&shm_path);
    fs::rename(&tmp_db, target_path)
        .map_err(|e| format!("No se pudo guardar {}: {e}", target_path.display()))?;
    let _ = fs::remove_file(&tmp_ndjson);

    Ok(format!(
        "Migración completada: {imported_tables} tablas y {imported_rows} filas guardadas en {}",
        target_path.display()
    ))
}

#[cfg(not(windows))]
pub fn migrate_mssql_to_sqlite<F>(
    _db: &DatabaseConfig,
    _target_path: &Path,
    _log: F,
) -> Result<String, String>
where
    F: FnMut(String),
{
    Err("La migración desde SQL Server solo está disponible en Windows.".to_string())
}
