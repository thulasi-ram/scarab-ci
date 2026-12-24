//! Which packs hold a member, asked once and kept.
//!
//! The records of one repository share nearly all their files, so most answers
//! serve again. An answer is only ever used to find a pack: whether it stays for
//! a record is decided for each record anew, and when nothing kept here fits, the
//! caller asks the database for that record itself.

use std::collections::HashMap;

use sqlx::PgPool;

use super::recent::Recent;
use super::{Member, Stored};

/// Holders kept of one member, the newest. A member can be in thousands of
/// packs: every drain stores its directories, so the empty one is in most.
const HOLDERS_EACH: i64 = 64;

/// Memory for the answers: 850,000 members that are in one pack each.
const BYTES_KEPT: usize = 128 * 1024 * 1024;

/// What an answer takes beside the numbers of its packs: its place in a map that
/// is up to half empty, and its allocation.
const BYTES_EACH: usize = 150;

/// Members that one statement asks for.
const ASKED_AT_ONCE: usize = 500;

/// A pack that others borrow from.
pub(super) struct Holder {
    pub stored: Stored,
    pub created_at: i64,
}

pub(super) struct Holders {
    packs: Vec<Holder>,
    number: HashMap<String, u32>,
    /// Per member its packs, the newest first.
    of: Recent<Member, Box<[u32]>>,
}

impl Default for Holders {
    fn default() -> Self {
        Self {
            packs: Vec::new(),
            number: HashMap::new(),
            of: Recent::within(BYTES_KEPT),
        }
    }
}

impl Holders {
    /// Ask for those of `members`, a page of them, that are not kept.
    pub async fn ask<'a>(
        &mut self,
        db: &PgPool,
        members: impl Iterator<Item = &'a Member>,
    ) -> Result<(), sqlx::Error> {
        let unknown: Vec<&Member> = members.filter(|m| self.of.get(m).is_none()).collect();
        for some in unknown.chunks(ASKED_AT_ONCE) {
            let at: Vec<i64> = (0..some.len() as i64).collect();
            let addresses: Vec<String> = some.iter().map(|member| member.address()).collect();
            let kinds: Vec<&str> = some.iter().map(|member| member.kind()).collect();
            let found: Vec<(i64, String, String, i64)> = sqlx::query_as(
                "SELECT w.at, o.pack_key, o.fence_key, o.created_at \
                 FROM unnest($1::bigint[], $2::text[], $3::text[]) AS w(at, address, kind) \
                 CROSS JOIN LATERAL ( \
                     SELECT m.pack_key, p.fence_key, p.created_at FROM depot_pack_members m \
                     JOIN depot_packs p ON p.pack_key = m.pack_key \
                     WHERE m.address = w.address AND m.kind = w.kind AND p.committed \
                     ORDER BY p.created_at DESC, p.pack_key LIMIT $4) o \
                 ORDER BY w.at, o.created_at DESC, o.pack_key",
            )
            .bind(&at)
            .bind(&addresses)
            .bind(&kinds)
            .bind(HOLDERS_EACH)
            .fetch_all(db)
            .await?;
            let mut packs: Vec<Vec<u32>> = vec![Vec::new(); some.len()];
            for (at, pack, fence, created_at) in found {
                let number = self.number(Stored { pack, fence }, created_at);
                packs[at as usize].push(number);
            }
            for (member, packs) in some.iter().zip(packs) {
                self.keep(**member, packs);
            }
        }
        Ok(())
    }

    fn number(&mut self, stored: Stored, created_at: i64) -> u32 {
        if let Some(&number) = self.number.get(&stored.pack) {
            return number;
        }
        let number = self.packs.len() as u32;
        self.number.insert(stored.pack.clone(), number);
        self.packs.push(Holder { stored, created_at });
        number
    }

    fn keep(&mut self, member: Member, packs: Vec<u32>) {
        let bytes = std::mem::size_of_val(packs.as_slice()) + BYTES_EACH;
        self.of.put(member, packs.into(), bytes);
    }

    /// The packs known to hold `member`, the newest first.
    pub fn of(&self, member: &Member) -> impl Iterator<Item = &Holder> {
        let packs = self.of.peek(member).into_iter().flatten();
        packs.map(|&number| &self.packs[number as usize])
    }
}
