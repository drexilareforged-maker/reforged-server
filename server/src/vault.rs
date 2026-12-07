// The map vault's checks (server 0.4.0, 2026-12-01): a map comes as a zip of its folder, made by the uploader's
// launcher. Only community maps whose author allows it are kept: the uploader says they made it or have its author's
// leave (and where), and every map waits for an admin before anyone else sees it. The original game's maps are never
// taken: their folder names are refused here, and the uploader's launcher refuses any map whose .scmap is byte for
// byte one of the game's own (it compares with the player's install).
/// A map's zip, at most
pub const MAX_ZIP: usize = 64 * 1024 * 1024;
pub const MAPS_PER_DAY: i64 = 5;

/// The names of the files in a zip (its central directory). Err: it isn't a zip this reads (ZIP64 isn't needed: 64 MB).
pub fn zip_names(d: &[u8]) -> Result<Vec<String>, String> {
    if d.len() < 22 || &d[..4] != b"PK\x03\x04" {
        return Err("That isn't a zip file.".into());
    }
    let from = d.len().saturating_sub(22 + 65535);
    let eocd = (from..=d.len() - 22).rev().find(|&i| &d[i..i + 4] == b"PK\x05\x06").ok_or("The zip has no directory at its end.")?;
    let u16at = |i: usize| u16::from_le_bytes([d[i], d[i + 1]]) as usize;
    let u32at = |i: usize| u32::from_le_bytes([d[i], d[i + 1], d[i + 2], d[i + 3]]) as usize;
    let count = u16at(eocd + 10);
    let mut p = u32at(eocd + 16);
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        if p + 46 > d.len() || &d[p..p + 4] != b"PK\x01\x02" {
            return Err("The zip's directory is damaged.".into());
        }
        let (n, extra, comment) = (u16at(p + 28), u16at(p + 30), u16at(p + 32));
        if p + 46 + n > d.len() {
            return Err("The zip's directory is damaged.".into());
        }
        out.push(String::from_utf8_lossy(&d[p + 46..p + 46 + n]).into_owned());
        p += 46 + n + extra + comment;
    }
    Ok(out)
}

/// A folder name the vault takes: letters, digits, `_`, `-`, `.` and spaces, 2 to 60 of them.
pub fn valid_folder(f: &str) -> bool {
    (2..=60).contains(&f.chars().count()) && f.chars().all(|c| c.is_ascii_alphanumeric() || "_-. ".contains(c)) && !f.starts_with('.') && !f.contains("..")
}

/// The original game's map folders: Supreme Commander's and Forged Alliance's skirmish maps and campaign missions
/// (SCMP_001, X1MP_012, SCCA_E01, X1CA_001, ...), and the tutorials.
pub fn an_original_map(folder: &str) -> bool {
    let f = folder.to_ascii_uppercase();
    ["SCMP_", "X1MP_", "SCCA_", "X1CA_", "SCPR_", "X1PR_", "SCTUT", "X1TUT"].iter().any(|p| f.starts_with(p))
}

/// The zip checked against its folder: every file inside `<folder>/`, no path that climbs out, a scenario file and a
/// map file. Ok: the number of files.
pub fn check_map_zip(d: &[u8], folder: &str) -> Result<usize, String> {
    let names = zip_names(d)?;
    let lower = folder.to_ascii_lowercase();
    let prefix = format!("{}/", lower);
    let mut scenario = false;
    let mut scmap = false;
    for n in &names {
        let l = n.replace('\\', "/").to_ascii_lowercase();
        if l.starts_with('/') || l.contains("../") || l.contains(':') || !l.starts_with(&prefix) {
            return Err(format!("The zip holds {}, which isn't inside the map's folder {}.", n, folder));
        }
        scenario |= l == format!("{}{}_scenario.lua", prefix, lower);
        scmap |= l.ends_with(".scmap");
    }
    if !scenario {
        return Err(format!("The zip has no {}/{}_scenario.lua.", folder, folder));
    }
    if !scmap {
        return Err("The zip has no .scmap file.".into());
    }
    Ok(names.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    // (a zip as Windows' tar.exe -a makes one: stored entries, then the directory)
    fn zip(names: &[&str]) -> Vec<u8> {
        let mut d = Vec::new();
        let mut dir = Vec::new();
        for n in names {
            let off = d.len() as u32;
            d.extend_from_slice(b"PK\x03\x04");
            d.extend_from_slice(&[20, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
            d.extend_from_slice(&(n.len() as u16).to_le_bytes());
            d.extend_from_slice(&[0, 0]);
            d.extend_from_slice(n.as_bytes());
            dir.extend_from_slice(b"PK\x01\x02");
            dir.extend_from_slice(&[0u8; 24]);
            dir.extend_from_slice(&(n.len() as u16).to_le_bytes());
            dir.extend_from_slice(&[0u8; 12]);
            dir.extend_from_slice(&off.to_le_bytes());
            dir.extend_from_slice(n.as_bytes());
        }
        let at = d.len() as u32;
        d.extend_from_slice(&dir);
        d.extend_from_slice(b"PK\x05\x06\0\0\0\0");
        d.extend_from_slice(&(names.len() as u16).to_le_bytes());
        d.extend_from_slice(&(names.len() as u16).to_le_bytes());
        d.extend_from_slice(&(dir.len() as u32).to_le_bytes());
        d.extend_from_slice(&at.to_le_bytes());
        d.extend_from_slice(&[0, 0]);
        d
    }

    #[test]
    fn map_zips() {
        let good = zip(&["Fields/", "Fields/Fields.scmap", "Fields/Fields_scenario.lua", "Fields/Fields_save.lua"]);
        assert_eq!(zip_names(&good).unwrap().len(), 4);
        assert_eq!(check_map_zip(&good, "Fields").unwrap(), 4);
        assert!(check_map_zip(&zip(&["Fields/Fields.scmap", "Other/x.lua", "Fields/Fields_scenario.lua"]), "Fields").is_err());
        assert!(check_map_zip(&zip(&["Fields/../../evil.lua", "Fields/Fields_scenario.lua", "Fields/Fields.scmap"]), "Fields").is_err());
        assert!(check_map_zip(&zip(&["Fields/Fields.scmap"]), "Fields").is_err(), "no scenario");
        assert!(zip_names(b"not a zip at all, not one bit").is_err());
        assert!(an_original_map("SCMP_009") && an_original_map("x1mp_012") && !an_original_map("Fields of Isis"));
        assert!(valid_folder("Fields of Isis") && !valid_folder("../x") && !valid_folder("a/b"));
    }
}
