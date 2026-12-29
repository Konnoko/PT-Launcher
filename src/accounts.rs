use std::path::Path;

use rusqlite::types::Value as SqlValue;
use rusqlite::{params_from_iter, Connection};
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::config::DatabaseConfig;
#[cfg(windows)]
use crate::network::hidden_cmd;

// Exact account flags from shared/account.h & Server/server/accountserver.cpp
pub const ACCOUNTFLAG_ACTIVATED: i32 = 2;
pub const ACCOUNTFLAG_GAMEMASTER: i32 = 16;
pub const ACCOUNTFLAG_ACCEPTED_LATEST_TOA: i32 = 32;
pub const ACCOUNTFLAG_APPROVED: i32 = 64;

pub const NORMAL_ACCOUNT_FLAG: i32 =
    ACCOUNTFLAG_ACTIVATED | ACCOUNTFLAG_ACCEPTED_LATEST_TOA | ACCOUNTFLAG_APPROVED; // 98
pub const GM_ACCOUNT_FLAG: i32 =
    NORMAL_ACCOUNT_FLAG | ACCOUNTFLAG_GAMEMASTER; // 114

#[derive(Clone, Debug)]
pub struct CreateAccountRequest {
    pub username: String,
    pub password: String,
    pub is_gm: bool,
    pub gm_level: u8,
}

#[derive(Serialize)]
struct SqlPayload {
    server: String,
    database: String,
    sql_user: String,
    sql_pass: String,
    username: String,
    password_hash: String,
    flag: i32,
    gm_type: i32,
    gm_level: i32,
    coins: i32,
}

/// Computes the exact password hash expected by `PristonTale-EU-main`:
/// `UPPERCASE(SHA256_HEX(UPPERCASE(username) + ":" + password))`
/// (verified in `game/game/GameCore.cpp:1237-1248`).
pub fn hash_priston_password(username: &str, password: &str) -> String {
    let raw = format!("{}:{password}", username.trim().to_ascii_uppercase());
    let digest = Sha256::digest(raw.as_bytes());
    let mut hex = String::with_capacity(64);
    for b in digest {
        hex.push_str(&format!("{b:02X}"));
    }
    hex
}

pub fn validate_account_input(username: &str, password: &str, confirm: &str) -> Result<(), String> {
    let u = username.trim();
    if u.len() < 3 || u.len() > 32 {
        return Err("El usuario debe tener entre 3 y 32 caracteres.".to_string());
    }
    if !u
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err("El usuario solo puede contener letras, números, '_' o '-'.".to_string());
    }
    if password.len() < 4 || password.len() > 32 {
        return Err("La contraseña debe tener entre 4 y 32 caracteres.".to_string());
    }
    if password != confirm {
        return Err("Las contraseñas no coinciden.".to_string());
    }
    Ok(())
}

/// Inserts a new Normal or Game Master account directly into SQL Server (`UserDB.dbo.UserInfo`)
/// using parameterized queries via `System.Data.SqlClient` (PowerShell) to avoid native ODBC deps.
pub fn create_account(
    req: &CreateAccountRequest,
    db: &DatabaseConfig,
    sqlite_path: Option<&Path>,
) -> Result<String, String> {
    let username = req.username.trim().to_string();
    let gm_level = if req.is_gm {
        req.gm_level.clamp(1, 4) as i32
    } else {
        0
    };
    let gm_type = if req.is_gm { 1 } else { 0 };
    let flag = if req.is_gm {
        GM_ACCOUNT_FLAG
    } else {
        NORMAL_ACCOUNT_FLAG
    };

    let payload = SqlPayload {
        server: db.server.trim().to_string(),
        database: if db.database.trim().is_empty() {
            "UserDB".to_string()
        } else {
            db.database.trim().to_string()
        },
        sql_user: db.user.trim().to_string(),
        sql_pass: db.password.clone(),
        username: username.clone(),
        password_hash: hash_priston_password(&username, &req.password),
        flag,
        gm_type,
        gm_level,
        coins: 0,
    };

    let json = serde_json::to_string(&payload)
        .map_err(|e| format!("Error serializando datos de cuenta: {e}"))?;

    if let Some(db_path) = sqlite_path {
        return run_sqlite_insert(db_path, &payload, req.is_gm, gm_level);
    }

    run_sql_insert(&json, &username, req.is_gm, gm_level)
}

fn run_sqlite_insert(
    db_path: &Path,
    payload: &SqlPayload,
    is_gm: bool,
    gm_level: i32,
) -> Result<String, String> {
    if !db_path.exists() {
        return Err(format!(
            "No se encontró {} (migra primero desde SQL Server).",
            db_path.display()
        ));
    }
    let conn = Connection::open(db_path)
        .map_err(|e| format!("No se pudo abrir priston.db: {e}"))?;
    let _ = conn.execute_batch("PRAGMA busy_timeout = 5000;");

    let exists: i64 = conn
        .query_row(
            "SELECT COUNT(1) FROM \"UserInfo\" WHERE \"AccountName\" = ?1 COLLATE NOCASE",
            [payload.username.as_str()],
            |row| row.get(0),
        )
        .map_err(|e| format!("No se pudo consultar UserInfo en priston.db: {e}"))?;
    if exists > 0 {
        return Err(format!("La cuenta '{}' ya existe.", payload.username));
    }

    let mut cols: Vec<(String, String, bool)> = Vec::new();
    {
        let mut stmt = conn
            .prepare("PRAGMA table_info(\"UserInfo\")")
            .map_err(|e| format!("Error leyendo columnas de UserInfo: {e}"))?;
        let rows = stmt
            .query_map([], |r| {
                let name: String = r.get(1)?;
                let dtype: String = r.get(2)?;
                let pk: i64 = r.get(5)?;
                Ok((name, dtype, pk > 0))
            })
            .map_err(|e| format!("Error iterando columnas de UserInfo: {e}"))?;
        for r in rows {
            if let Ok(item) = r {
                cols.push(item);
            }
        }
    }

    let mut names: Vec<String> = Vec::new();
    let mut vals: Vec<SqlValue> = Vec::new();

    for (cname, dtype, is_pk) in cols {
        let lower = cname.to_ascii_lowercase();
        if is_pk && lower == "id" {
            continue;
        }
        let val: Option<SqlValue> = match lower.as_str() {
            "accountname" => Some(SqlValue::Text(payload.username.clone())),
            "password" => Some(SqlValue::Text(payload.password_hash.clone())),
            "flag" => Some(SqlValue::Integer(payload.flag as i64)),
            "active" => Some(SqlValue::Integer(1)),
            "coins" => Some(SqlValue::Integer(payload.coins as i64)),
            "coinstraded" => Some(SqlValue::Integer(0)),
            "gamemastertype" => Some(SqlValue::Integer(payload.gm_type as i64)),
            "gamemasterlevel" => Some(SqlValue::Integer(payload.gm_level as i64)),
            "gamemastermacaddress" => Some(SqlValue::Text(String::new())),
            "banstatus" => Some(SqlValue::Integer(0)),
            "ismuted" => Some(SqlValue::Integer(0)),
            "mutecount" => Some(SqlValue::Integer(0)),
            "email" => Some(SqlValue::Text(format!("{}@local", payload.username))),
            _ => {
                let dt = dtype.to_ascii_lowercase();
                if dt.contains("int") {
                    Some(SqlValue::Integer(0))
                } else if dt.contains("real") || dt.contains("float") {
                    Some(SqlValue::Real(0.0))
                } else {
                    Some(SqlValue::Text(String::new()))
                }
            }
        };
        if let Some(v) = val {
            names.push(format!("\"{}\"", cname.replace('"', "\"\"")));
            vals.push(v);
        }
    }

    if names.is_empty() {
        return Err("La tabla UserInfo en priston.db no tiene columnas válidas.".to_string());
    }

    let placeholders: Vec<&str> = vec!["?"; names.len()];
    let sql = format!(
        "INSERT INTO \"UserInfo\" ({}) VALUES ({});",
        names.join(", "),
        placeholders.join(", ")
    );
    conn.execute(&sql, params_from_iter(vals))
        .map_err(|e| format!("Error insertando cuenta en priston.db: {e}"))?;

    if is_gm {
        Ok(format!(
            "Cuenta Game Master '{}' creada en priston.db (GM Nivel {gm_level}).",
            payload.username
        ))
    } else {
        Ok(format!(
            "Cuenta normal '{}' creada en priston.db.",
            payload.username
        ))
    }
}

#[cfg(windows)]
fn run_sql_insert(
    payload_json: &str,
    username: &str,
    is_gm: bool,
    gm_level: i32,
) -> Result<String, String> {
    const PS_SCRIPT: &str = r#"
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8
try {
    $p = $env:PT_ACC_PAYLOAD | ConvertFrom-Json
    Add-Type -AssemblyName System.Data
    $csb = New-Object System.Data.SqlClient.SqlConnectionStringBuilder
    $csb["Server"] = [string]$p.server
    $csb["Database"] = [string]$p.database
    $csb["TrustServerCertificate"] = $true
    $csb["Connect Timeout"] = 5
    if ([string]::IsNullOrWhiteSpace($p.sql_user)) {
        $csb["Integrated Security"] = $true
    } else {
        $csb["Integrated Security"] = $false
        $csb["User ID"] = [string]$p.sql_user
        $csb["Password"] = [string]$p.sql_pass
    }

    $conn = New-Object System.Data.SqlClient.SqlConnection $csb.ConnectionString
    $conn.Open()
    try {
        $chk = $conn.CreateCommand()
        $chk.CommandText = "SELECT COUNT(1) FROM [dbo].[UserInfo] WHERE [AccountName] = @u"
        [void]$chk.Parameters.AddWithValue("@u", [string]$p.username)
        $exists = [int]$chk.ExecuteScalar()
        if ($exists -gt 0) {
            Write-Output "ERR:La cuenta '$($p.username)' ya existe."
            exit 2
        }

        $colCmd = $conn.CreateCommand()
        $colCmd.CommandText = @"
SELECT COLUMN_NAME, DATA_TYPE, IS_NULLABLE, COLUMN_DEFAULT,
       COLUMNPROPERTY(OBJECT_ID('dbo.UserInfo'), COLUMN_NAME, 'IsIdentity') AS IS_IDENT
FROM INFORMATION_SCHEMA.COLUMNS
WHERE TABLE_NAME = 'UserInfo' AND TABLE_SCHEMA = 'dbo'
"@
        $cols = @{}
        $rdr = $colCmd.ExecuteReader()
        while ($rdr.Read()) {
            $cname = [string]$rdr["COLUMN_NAME"]
            $isIdent = 0
            if (-not [DBNull]::Value.Equals($rdr["IS_IDENT"])) {
                $isIdent = [int]$rdr["IS_IDENT"]
            }
            $cols[$cname.ToLowerInvariant()] = @{
                name = $cname
                dtype = ([string]$rdr["DATA_TYPE"]).ToLowerInvariant()
                nullable = ([string]$rdr["IS_NULLABLE"]).ToUpperInvariant() -eq "YES"
                has_default = -not [DBNull]::Value.Equals($rdr["COLUMN_DEFAULT"])
                is_identity = ($isIdent -eq 1)
            }
        }
        $rdr.Close()

        if ($cols.Count -eq 0) {
            Write-Output "ERR:No se encontró la tabla dbo.UserInfo en '$($p.database)'."
            exit 3
        }

        $names = New-Object System.Collections.Generic.List[string]
        $params = New-Object System.Collections.Generic.List[string]
        $ins = $conn.CreateCommand()

        $desired = [ordered]@{
            "accountname" = [string]$p.username
            "password" = [string]$p.password_hash
            "flag" = [int]$p.flag
            "active" = 1
            "coins" = [int]$p.coins
            "coinstraded" = 0
            "gamemastertype" = [int]$p.gm_type
            "gamemasterlevel" = [int]$p.gm_level
            "gamemastermacaddress" = ""
            "banstatus" = 0
            "ismuted" = 0
            "mutecount" = 0
            "email" = "$($p.username)@local"
        }

        $dateKeys = @("createddate","datejoined","regisday","registereddate","joindate","creationdate","datecreated")
        $idx = 0
        $used = @{}

        foreach ($k in $desired.Keys) {
            if ($cols.ContainsKey($k)) {
                $cinfo = $cols[$k]
                if ($cinfo.is_identity) { continue }
                $pname = "@p$idx"
                $idx++
                $names.Add("[$($cinfo.name)]")
                $params.Add($pname)
                [void]$ins.Parameters.AddWithValue($pname, $desired[$k])
                $used[$k] = $true
            }
        }

        foreach ($dk in $dateKeys) {
            if ($cols.ContainsKey($dk) -and -not $used.ContainsKey($dk)) {
                $cinfo = $cols[$dk]
                if (-not $cinfo.has_default -and -not $cinfo.is_identity) {
                    $names.Add("[$($cinfo.name)]")
                    $params.Add("GETDATE()")
                    $used[$dk] = $true
                }
            }
        }

        foreach ($k in $cols.Keys) {
            if ($used.ContainsKey($k)) { continue }
            $cinfo = $cols[$k]
            if ($cinfo.is_identity) { continue }
            if (-not $cinfo.nullable -and -not $cinfo.has_default) {
                $names.Add("[$($cinfo.name)]")
                if ($cinfo.dtype -match "date|time") {
                    $params.Add("GETDATE()")
                } elseif ($cinfo.dtype -match "int|bit|decimal|numeric|float|real|money") {
                    $pname = "@p$idx"
                    $idx++
                    $params.Add($pname)
                    [void]$ins.Parameters.AddWithValue($pname, 0)
                } else {
                    $pname = "@p$idx"
                    $idx++
                    $params.Add($pname)
                    [void]$ins.Parameters.AddWithValue($pname, "")
                }
            }
        }

        $ins.CommandText = "INSERT INTO [dbo].[UserInfo] ($($names -join ', ')) VALUES ($($params -join ', '))"
        [void]$ins.ExecuteNonQuery()
        Write-Output "OK"
    } finally {
        $conn.Close()
    }
} catch {
    Write-Output "ERR:$($_.Exception.Message)"
    exit 1
}
"#;

    let output = hidden_cmd("powershell")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            PS_SCRIPT,
        ])
        .env("PT_ACC_PAYLOAD", payload_json)
        .output()
        .map_err(|e| format!("No se pudo ejecutar PowerShell para conectar a SQL Server: {e}"))?;

    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();

    if output.status.success() && stdout.lines().any(|l| l.trim() == "OK") {
        if is_gm {
            Ok(format!(
                "Cuenta Game Master '{username}' creada (GM Nivel {gm_level})."
            ))
        } else {
            Ok(format!("Cuenta normal '{username}' creada correctamente."))
        }
    } else if let Some(msg) = stdout.lines().find_map(|l| l.trim().strip_prefix("ERR:")) {
        Err(msg.trim().to_string())
    } else if !stderr.is_empty() {
        Err(stderr)
    } else if !stdout.is_empty() {
        Err(stdout)
    } else {
        Err("Error desconocido al crear la cuenta en SQL Server.".to_string())
    }
}

#[cfg(not(windows))]
fn run_sql_insert(
    _payload_json: &str,
    _username: &str,
    _is_gm: bool,
    _gm_level: i32,
) -> Result<String, String> {
    Err("La creación de cuentas en SQL Server solo está disponible en Windows.".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_priston_tale_eu_sha256_formula() {
        assert_eq!(
            hash_priston_password("admin", "123456"),
            "6CCDEEF78D42BCA3BBACA378E9AB180801DF781434AE4709BA696905CB67F218"
        );
    }

    #[test]
    fn validates_account_fields() {
        assert!(validate_account_input("koko", "1234", "1234").is_ok());
        assert!(validate_account_input("ab", "1234", "1234").is_err());
        assert!(validate_account_input("koko", "1234", "4321").is_err());
        assert!(validate_account_input("ko ko", "1234", "1234").is_err());
    }
}
