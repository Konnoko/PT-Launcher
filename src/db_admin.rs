use std::path::Path;

use rusqlite::{params, Connection};

use crate::accounts::{hash_priston_password, ACCOUNTFLAG_GAMEMASTER, GM_ACCOUNT_FLAG, NORMAL_ACCOUNT_FLAG};

#[derive(Clone, Debug)]
pub struct AccountRow {
    pub id: i64,
    pub account_name: String,
    pub is_gm: bool,
    pub gm_level: u8,
    pub coins: i64,
    pub banned: bool,
    pub new_password: String,
    pub confirm_delete: bool,
}

#[derive(Clone, Debug)]
pub struct CharacterRow {
    pub id: i64,
    pub account_name: String,
    pub name: String,
    pub level: i64,
    pub gold: i64,
}

#[derive(Clone, Debug)]
pub struct MonsterRow {
    pub monster_id: i64,
    pub name: String,
    pub level: i64,
    pub hp: i64,
    pub exp: i64,
    pub drop_qty: i64,
}

#[derive(Clone, Debug)]
pub struct DropRow {
    pub row_id: i64,
    pub id_col: String,
    pub drop_id: i64,
    pub items: String,
    pub chance: i64,
    pub gold_min: i64,
    pub gold_max: i64,
}

fn open_db(db_path: &Path) -> Result<Connection, String> {
    if !db_path.exists() {
        return Err(format!(
            "No se encontró {} (migra primero desde SQL Server).",
            db_path.display()
        ));
    }
    let conn = Connection::open(db_path)
        .map_err(|e| format!("No se pudo abrir priston.db: {e}"))?;
    let _ = conn.execute_batch("PRAGMA busy_timeout = 5000;");
    Ok(conn)
}

fn table_columns(conn: &Connection, table: &str) -> Result<Vec<String>, String> {
    let sql = format!("PRAGMA table_info(\"{}\")", table.replace('"', "\"\""));
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| format!("Error leyendo esquema de {table}: {e}"))?;
    let rows = stmt
        .query_map([], |r| r.get::<_, String>(1))
        .map_err(|e| format!("Error iterando esquema de {table}: {e}"))?;
    let mut out = Vec::new();
    for r in rows {
        if let Ok(name) = r {
            out.push(name);
        }
    }
    Ok(out)
}

fn find_col(cols: &[String], candidates: &[&str]) -> Option<String> {
    for c in candidates {
        if let Some(found) = cols.iter().find(|n| n.eq_ignore_ascii_case(c)) {
            return Some(found.clone());
        }
    }
    None
}

fn qi(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

pub fn list_accounts(db_path: &Path, filter: &str) -> Result<Vec<AccountRow>, String> {
    let conn = open_db(db_path)?;
    let pattern = format!("%{}%", filter.trim());
    let mut stmt = conn
        .prepare(
            "SELECT \"ID\", \"AccountName\", IFNULL(\"Flag\", 0), IFNULL(\"GameMasterLevel\", 0), \
             IFNULL(\"Coins\", 0), IFNULL(\"BanStatus\", 0) \
             FROM \"UserInfo\" \
             WHERE \"AccountName\" LIKE ?1 COLLATE NOCASE \
             ORDER BY \"ID\" DESC LIMIT 80",
        )
        .map_err(|e| format!("Error consultando UserInfo: {e}"))?;
    let rows = stmt
        .query_map(params![pattern], |r| {
            let id: i64 = r.get(0)?;
            let account_name: String = r.get(1)?;
            let flag: i64 = r.get(2)?;
            let gm_level_raw: i64 = r.get(3)?;
            let coins: i64 = r.get(4)?;
            let ban: i64 = r.get(5)?;
            let is_gm = (flag & ACCOUNTFLAG_GAMEMASTER as i64) != 0 || gm_level_raw > 0;
            let gm_level = if is_gm {
                gm_level_raw.clamp(1, 4) as u8
            } else {
                0
            };
            Ok(AccountRow {
                id,
                account_name,
                is_gm,
                gm_level,
                coins,
                banned: ban != 0,
                new_password: String::new(),
                confirm_delete: false,
            })
        })
        .map_err(|e| format!("Error leyendo UserInfo: {e}"))?;
    let mut out = Vec::new();
    for r in rows {
        if let Ok(item) = r {
            out.push(item);
        }
    }
    Ok(out)
}

pub fn update_account(
    db_path: &Path,
    id: i64,
    is_gm: bool,
    gm_level: u8,
    coins: i64,
    banned: bool,
) -> Result<(), String> {
    let conn = open_db(db_path)?;
    let flag = if is_gm {
        GM_ACCOUNT_FLAG as i64
    } else {
        NORMAL_ACCOUNT_FLAG as i64
    };
    let gm_type: i64 = if is_gm { 1 } else { 0 };
    let gm_lvl: i64 = if is_gm { gm_level.clamp(1, 4) as i64 } else { 0 };
    let ban_i: i64 = if banned { 1 } else { 0 };
    conn.execute(
        "UPDATE \"UserInfo\" SET \"Flag\"=?1, \"GameMasterType\"=?2, \"GameMasterLevel\"=?3, \
         \"Coins\"=?4, \"BanStatus\"=?5 WHERE \"ID\"=?6",
        params![flag, gm_type, gm_lvl, coins, ban_i, id],
    )
    .map_err(|e| format!("Error actualizando cuenta: {e}"))?;
    Ok(())
}

pub fn reset_account_password(
    db_path: &Path,
    id: i64,
    account_name: &str,
    new_password: &str,
) -> Result<(), String> {
    if new_password.len() < 4 || new_password.len() > 32 {
        return Err("La nueva contraseña debe tener entre 4 y 32 caracteres.".to_string());
    }
    let conn = open_db(db_path)?;
    let hash = hash_priston_password(account_name, new_password);
    conn.execute(
        "UPDATE \"UserInfo\" SET \"Password\"=?1 WHERE \"ID\"=?2",
        params![hash, id],
    )
    .map_err(|e| format!("Error cambiando contraseña: {e}"))?;
    Ok(())
}

pub fn delete_account(db_path: &Path, id: i64) -> Result<(), String> {
    let conn = open_db(db_path)?;
    conn.execute("DELETE FROM \"UserInfo\" WHERE \"ID\"=?1", params![id])
        .map_err(|e| format!("Error eliminando cuenta: {e}"))?;
    Ok(())
}

pub fn list_characters(db_path: &Path, filter: &str) -> Result<Vec<CharacterRow>, String> {
    let conn = open_db(db_path)?;
    let pattern = format!("%{}%", filter.trim());
    let mut stmt = conn
        .prepare(
            "SELECT \"ID\", IFNULL(\"AccountName\", ''), IFNULL(\"Name\", ''), \
             IFNULL(\"Level\", 1), IFNULL(\"Gold\", 0) \
             FROM \"CharacterInfo\" \
             WHERE \"Name\" LIKE ?1 COLLATE NOCASE OR \"AccountName\" LIKE ?1 COLLATE NOCASE \
             ORDER BY \"Level\" DESC, \"ID\" DESC LIMIT 80",
        )
        .map_err(|e| format!("Error consultando CharacterInfo: {e}"))?;
    let rows = stmt
        .query_map(params![pattern], |r| {
            Ok(CharacterRow {
                id: r.get(0)?,
                account_name: r.get(1)?,
                name: r.get(2)?,
                level: r.get(3)?,
                gold: r.get(4)?,
            })
        })
        .map_err(|e| format!("Error leyendo CharacterInfo: {e}"))?;
    let mut out = Vec::new();
    for r in rows {
        if let Ok(item) = r {
            out.push(item);
        }
    }
    Ok(out)
}

pub fn update_character(db_path: &Path, id: i64, level: i64, gold: i64) -> Result<(), String> {
    let conn = open_db(db_path)?;
    conn.execute(
        "UPDATE \"CharacterInfo\" SET \"Level\"=?1, \"Gold\"=?2 WHERE \"ID\"=?3",
        params![level.clamp(1, 200), gold.max(0), id],
    )
    .map_err(|e| format!("Error actualizando personaje: {e}"))?;
    Ok(())
}

pub fn search_monsters(db_path: &Path, filter: &str) -> Result<Vec<MonsterRow>, String> {
    let conn = open_db(db_path)?;
    let pattern = format!("%{}%", filter.trim());
    let mut stmt = conn
        .prepare(
            "SELECT IFNULL(\"MonsterID\", 0), IFNULL(\"Name\", ''), IFNULL(\"Level\", 1), \
             IFNULL(\"HealthPoint\", 1), IFNULL(\"EXP\", 0), IFNULL(\"DropQuantity\", 1) \
             FROM \"MonsterList\" \
             WHERE \"Name\" LIKE ?1 COLLATE NOCASE \
             ORDER BY \"Level\" ASC, \"Name\" ASC LIMIT 60",
        )
        .map_err(|e| format!("Error consultando MonsterList: {e}"))?;
    let rows = stmt
        .query_map(params![pattern], |r| {
            Ok(MonsterRow {
                monster_id: r.get(0)?,
                name: r.get(1)?,
                level: r.get(2)?,
                hp: r.get(3)?,
                exp: r.get(4)?,
                drop_qty: r.get(5)?,
            })
        })
        .map_err(|e| format!("Error leyendo MonsterList: {e}"))?;
    let mut out = Vec::new();
    for r in rows {
        if let Ok(item) = r {
            out.push(item);
        }
    }
    Ok(out)
}

pub fn update_monster(
    db_path: &Path,
    monster_id: i64,
    name: &str,
    hp: i64,
    exp: i64,
    drop_qty: i64,
) -> Result<(), String> {
    let conn = open_db(db_path)?;
    conn.execute(
        "UPDATE \"MonsterList\" SET \"HealthPoint\"=?1, \"EXP\"=?2, \"DropQuantity\"=?3 \
         WHERE \"MonsterID\"=?4 AND \"Name\"=?5",
        params![hp.max(1), exp.max(0), drop_qty.clamp(0, 20), monster_id, name],
    )
    .map_err(|e| format!("Error actualizando monstruo: {e}"))?;
    Ok(())
}

pub fn search_drops(db_path: &Path, filter: &str) -> Result<Vec<DropRow>, String> {
    let conn = open_db(db_path)?;
    let cols = table_columns(&conn, "DropItem")?;
    if cols.len() < 6 {
        return Err("La tabla DropItem no existe o no tiene las columnas esperadas.".to_string());
    }
    let id_col = cols[0].clone();
    let drop_id_col = find_col(&cols, &["DropID"]).unwrap_or_else(|| cols[1].clone());
    let items_col = find_col(&cols, &["Items", "Item", "ItemCode"]).unwrap_or_else(|| cols[2].clone());
    let chance_col = find_col(&cols, &["Chance"]).unwrap_or_else(|| cols[3].clone());
    let gmin_col = find_col(&cols, &["GoldMin", "MinGold"]).unwrap_or_else(|| cols[4].clone());
    let gmax_col = find_col(&cols, &["GoldMax", "MaxGold"]).unwrap_or_else(|| cols[5].clone());

    let trimmed = filter.trim();
    let sql = if trimmed.is_empty() {
        format!(
            "SELECT {}, IFNULL({}, 0), IFNULL({}, ''), IFNULL({}, 0), IFNULL({}, 0), IFNULL({}, 0) \
             FROM \"DropItem\" WHERE {} > 0 ORDER BY {} ASC, {} DESC LIMIT 60",
            qi(&id_col),
            qi(&drop_id_col),
            qi(&items_col),
            qi(&chance_col),
            qi(&gmin_col),
            qi(&gmax_col),
            qi(&drop_id_col),
            qi(&drop_id_col),
            qi(&chance_col),
        )
    } else {
        format!(
            "SELECT {}, IFNULL({}, 0), IFNULL({}, ''), IFNULL({}, 0), IFNULL({}, 0), IFNULL({}, 0) \
             FROM \"DropItem\" \
             WHERE {} > 0 AND (CAST({} AS TEXT) = ?1 OR {} LIKE ?2 COLLATE NOCASE) \
             ORDER BY {} ASC, {} DESC LIMIT 60",
            qi(&id_col),
            qi(&drop_id_col),
            qi(&items_col),
            qi(&chance_col),
            qi(&gmin_col),
            qi(&gmax_col),
            qi(&drop_id_col),
            qi(&drop_id_col),
            qi(&items_col),
            qi(&drop_id_col),
            qi(&chance_col),
        )
    };

    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| format!("Error consultando DropItem: {e}"))?;

    let mut out = Vec::new();
    let map_row = |r: &rusqlite::Row<'_>| -> rusqlite::Result<DropRow> {
        Ok(DropRow {
            row_id: r.get(0)?,
            id_col: id_col.clone(),
            drop_id: r.get(1)?,
            items: r.get(2)?,
            chance: r.get(3)?,
            gold_min: r.get(4)?,
            gold_max: r.get(5)?,
        })
    };

    if trimmed.is_empty() {
        let rows = stmt
            .query_map([], map_row)
            .map_err(|e| format!("Error leyendo DropItem: {e}"))?;
        for r in rows {
            if let Ok(item) = r {
                out.push(item);
            }
        }
    } else {
        let like_pat = format!("%{trimmed}%");
        let rows = stmt
            .query_map(params![trimmed, like_pat], map_row)
            .map_err(|e| format!("Error leyendo DropItem: {e}"))?;
        for r in rows {
            if let Ok(item) = r {
                out.push(item);
            }
        }
    }
    Ok(out)
}

pub fn update_drop(
    db_path: &Path,
    row: &DropRow,
) -> Result<(), String> {
    let conn = open_db(db_path)?;
    let cols = table_columns(&conn, "DropItem")?;
    if cols.len() < 6 {
        return Err("La tabla DropItem no tiene las columnas esperadas.".to_string());
    }
    let items_col = find_col(&cols, &["Items", "Item", "ItemCode"]).unwrap_or_else(|| cols[2].clone());
    let chance_col = find_col(&cols, &["Chance"]).unwrap_or_else(|| cols[3].clone());
    let gmin_col = find_col(&cols, &["GoldMin", "MinGold"]).unwrap_or_else(|| cols[4].clone());
    let gmax_col = find_col(&cols, &["GoldMax", "MaxGold"]).unwrap_or_else(|| cols[5].clone());

    let sql = format!(
        "UPDATE \"DropItem\" SET {}=?1, {}=?2, {}=?3, {}=?4 WHERE {}=?5",
        qi(&items_col),
        qi(&chance_col),
        qi(&gmin_col),
        qi(&gmax_col),
        qi(&row.id_col),
    );
    conn.execute(
        &sql,
        params![
            row.items.trim(),
            row.chance.max(0),
            row.gold_min.max(0),
            row.gold_max.max(0),
            row.row_id
        ],
    )
    .map_err(|e| format!("Error actualizando drop: {e}"))?;
    Ok(())
}
