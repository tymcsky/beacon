//! Everyone we share a server with, in one list, so the app can offer to
//! message anyone without knowing which server they're in.

use std::collections::{BTreeMap, HashMap};

use anyhow::Result;
use beacon_core::{PublicKey, ServerId};
use beacon_store::{RosterEntry, Standing};

use crate::{Node, PeerStatus};

/// Someone in at least one of our servers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Person {
    /// Their account.
    pub id: PublicKey,
    /// The name they last went by anywhere.
    pub name: String,
    /// The servers we share with them, in our server order.
    pub servers: Vec<ServerId>,
    /// Their status, if they're online in any server we share.
    pub status: Option<PeerStatus>,
}

impl Node {
    /// Everyone in a server with us (not us), online first, then by name.
    pub fn people(&self) -> Result<Vec<Person>> {
        let mut rosters = Vec::new();
        let mut statuses = HashMap::new();
        for server in self.servers()? {
            rosters.push((server.id, self.roster(server.id)?));
            for (peer, status) in self.statuses(server.id) {
                statuses.entry(peer).or_insert(status);
            }
        }
        let mut people = gather(&self.id(), rosters);
        for p in &mut people {
            p.name = self.peer_name(&p.id);
            p.status = statuses.remove(&p.id);
        }
        sort(&mut people);
        Ok(people)
    }
}

/// One entry per person who is in any of `rosters` now, with the servers
/// they're in. Names and statuses are filled in by the caller.
fn gather(me: &PublicKey, rosters: Vec<(ServerId, Vec<RosterEntry>)>) -> Vec<Person> {
    let mut by_id: BTreeMap<PublicKey, Person> = BTreeMap::new();
    for (server, roster) in rosters {
        for entry in roster {
            if entry.member == *me || entry.standing != Standing::Joined {
                continue;
            }
            by_id
                .entry(entry.member)
                .or_insert_with(|| Person {
                    id: entry.member,
                    name: entry.name.clone(),
                    servers: Vec::new(),
                    status: None,
                })
                .servers
                .push(server);
        }
    }
    by_id.into_values().collect()
}

/// Online people first, then by name, ignoring case.
fn sort(people: &mut [Person]) {
    people.sort_by_cached_key(|p| (p.status.is_none(), p.name.to_lowercase()));
}

#[cfg(test)]
mod tests {
    use super::*;
    use beacon_core::{Availability, SecretKey};

    fn entry(who: &PublicKey, name: &str, standing: Standing) -> RosterEntry {
        RosterEntry {
            member: *who,
            name: name.into(),
            standing,
            at_ms: 1,
        }
    }

    #[test]
    fn everyone_once_with_the_servers_we_share() {
        let me = SecretKey::generate().public();
        let (ann, bo) = (
            SecretKey::generate().public(),
            SecretKey::generate().public(),
        );
        let (s1, s2) = (ServerId([1; 32]), ServerId([2; 32]));
        let people = gather(
            &me,
            vec![
                (
                    s1,
                    vec![
                        entry(&me, "me", Standing::Joined),
                        entry(&ann, "ann", Standing::Joined),
                    ],
                ),
                (
                    s2,
                    vec![
                        entry(&ann, "ann", Standing::Joined),
                        entry(&bo, "bo", Standing::Left),
                    ],
                ),
            ],
        );
        assert_eq!(people.len(), 1, "not us, and not someone who left");
        assert_eq!(people[0].id, ann);
        assert_eq!(people[0].servers, vec![s1, s2]);
    }

    #[test]
    fn online_first_then_by_name() {
        let person = |name: &str, online: bool| Person {
            id: SecretKey::generate().public(),
            name: name.into(),
            servers: Vec::new(),
            status: online.then_some(PeerStatus {
                availability: Availability::Online,
                game: None,
            }),
        };
        let mut people = vec![
            person("zed", false),
            person("bea", false),
            person("Yan", true),
            person("al", true),
        ];
        sort(&mut people);
        let names: Vec<_> = people.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["al", "Yan", "bea", "zed"]);
    }
}
