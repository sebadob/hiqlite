use bincode_next::{Decode, Encode};
use rust_embed::RustEmbed;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;

pub struct Migrations;

impl Migrations {
    pub fn build<T: RustEmbed>() -> Vec<Migration> {
        match Self::try_build::<T>() {
            Ok(m) => m,
            Err(err) => {
                panic!("{err}");
            }
        }
    }

    pub fn try_build<T: RustEmbed>() -> Result<Vec<Migration>, Cow<'static, str>> {
        let mut files = Vec::with_capacity(2);
        for name in T::iter() {
            match name.split_once('_') {
                None => {
                    return Err(
                        "Migration file name format is: `<integer>_<migration_name>.sql`".into(),
                    );
                }
                Some((id, _)) => match id.parse::<u32>() {
                    Ok(id) => {
                        files.push((id, name));
                    }
                    Err(_) => {
                        return Err(
                            "Migration scripts must start with an increasing integer with no \
                                gaps and starting at index 1; \
                                format: `<integer>_<migration_name>.sql`"
                                .into(),
                        );
                    }
                },
            }
        }
        if files.is_empty() {
            return Ok(Vec::default());
        }

        files.sort_by(|(a, _), (b, _)| a.partial_cmp(b).unwrap());
        if let Some((first_id, _)) = files.first()
            && *first_id != 1
        {
            return Err("Migrations must start at index 1".into());
        }

        let mut res: Vec<Migration> = Vec::with_capacity(files.len());

        for (id, file_name) in files {
            let data = T::get(file_name.as_ref()).unwrap();
            let hash = hex::encode(data.metadata.sha256_hash());
            let content = data.data.to_vec();

            let Some(stripped) = file_name.strip_suffix(".sql") else {
                return Err("Migration scripts must always end with .sql".into());
            };
            // was valid above already
            let (_, name) = stripped.split_once('_').unwrap();

            let migration = Migration {
                id,
                name: name.to_string(),
                hash,
                content,
            };

            let len = res.len();
            if len > 0 && migration.id != (res[len - 1].id + 1) {
                let last_id = res[len - 1].id;
                if migration.id == last_id {
                    return Err(
                        format!("Migration index has a duplicate id {}", migration.id).into(),
                    );
                }
                return Err(format!(
                    "Migration index has a gap: {} does not follow {}",
                    migration.id, last_id,
                )
                .into());
            }

            res.push(migration);
        }

        Ok(res)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct Migration {
    pub id: u32,
    pub name: String,
    /// sha256 hash as hex
    pub hash: String,
    pub content: Vec<u8>,
}

impl Migration {
    /// Whether the raw content opts in to disabled foreign keys with an exact first-line marker.
    pub(crate) fn disables_foreign_keys(&self, directive: &mut Option<regex::Regex>) -> bool {
        let first_line = self
            .content
            .split(|byte| *byte == b'\n')
            .next()
            .unwrap_or_default();
        let Ok(first_line) = std::str::from_utf8(first_line) else {
            return false;
        };

        if let Some(directive) = directive {
            return directive.is_match(first_line);
        }

        let compiled = regex::Regex::new(r"(?i)^\s*--\s*foreign_keys\s*=\s*off\s*$")
            .expect("the foreign keys migration directive regex is valid");
        let matched = compiled.is_match(first_line);
        *directive = Some(compiled);
        matched
    }
}

/// Applied migrations to the database.
///
/// Can be retrieved with `.query_map("SELECT * FROM _migrations", params!())`
#[derive(Debug, Clone)]
pub struct AppliedMigration {
    pub id: u32,
    pub name: String,
    pub ts: i64,
    /// sha256 hash as hex
    pub hash: String,
}

impl From<&mut crate::Row<'_>> for AppliedMigration {
    fn from(row: &mut crate::Row<'_>) -> Self {
        Self {
            // Ids are written by the migration writer itself, always a positive counter.
            id: row.get::<i64>("id").cast_unsigned() as u32,
            name: row.get("name"),
            ts: row.get("ts"),
            hash: row.get("hash"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Migration;

    fn migration(content: &[u8]) -> Migration {
        Migration {
            id: 1,
            name: "directive".to_string(),
            hash: "unchanged-hash".to_string(),
            content: content.to_vec(),
        }
    }

    #[test]
    fn foreign_keys_directive_accepts_only_the_exact_first_line_forms() {
        let mut directive = None;
        let accepted = [
            "-- foreign_keys = off",
            "-- foreign_keys = OFF",
            "--foreign_keys=off",
            "--   FOREIGN_KEYS   =   off",
            " \t--\tforeign_keys\t=\toff\t \r",
            "-- foreign_keys = off\nCREATE TABLE test (id INTEGER)",
        ];
        for content in accepted {
            assert!(
                migration(content.as_bytes()).disables_foreign_keys(&mut directive),
                "accepted directive: {content:?}"
            );
        }

        let rejected = [
            "",
            "\n-- foreign_keys = off",
            "-- a comment\n-- foreign_keys = off",
            "CREATE TABLE test (id INTEGER)\n-- foreign_keys = off",
            "CREATE TABLE test (id INTEGER) -- foreign_keys = off",
            "-- foreign_keys = off trailing",
            "-- foreign_keys = off -- trailing",
            "-- foreign_keys = on",
            "-- foreign_keys off",
            "-- foreign_keys = offful",
        ];
        for content in rejected {
            assert!(
                !migration(content.as_bytes()).disables_foreign_keys(&mut directive),
                "rejected directive: {content:?}"
            );
        }

        assert!(!migration(b"-- foreign_keys = off\xff").disables_foreign_keys(&mut directive));
    }

    #[test]
    fn foreign_keys_directive_does_not_change_content_or_hash() {
        let migration = migration(b"-- foreign_keys = off\nCREATE TABLE test (id INTEGER)");
        let original = migration.clone();
        let mut directive = None;

        assert!(migration.disables_foreign_keys(&mut directive));
        assert_eq!(migration, original);
    }
}
