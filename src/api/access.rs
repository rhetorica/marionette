//! Who may use the API, and for what.
//!
//! A token says what may be done; the caller must also be somebody the token
//! is meant for. The grid vouches for the sender of an instant message, and
//! for the owner of an object that sends one. Nothing vouches for the
//! `X-SecondLife-Owner-Key` header of a web request: anyone can write it, and
//! Linden Lab does not say which addresses its requests come from. A script
//! can prove itself once by IM instead, with `authorize`, and then use the
//! key it chose there as its token over HTTP.

use serde::Deserialize;
use std::net::IpAddr;
use std::time::{Duration, Instant};
use uuid::Uuid;

/// Long enough that nobody guesses it. A key from `llGenerateKey` has 36.
pub const SHORTEST_SECRET: usize = 32;
/// How long a key from `authorize` works.
pub const KEY_LIFE: Duration = Duration::from_secs(24 * 3600);
const MOST_KEYS: usize = 200;

/// Commands that `"*"` does not include, and that a caller nobody vouches for
/// cannot use.
const SENSITIVE: [&str; 1] = ["pay"];

/// A `[[token]]` of the configuration.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Token {
    /// For the log only.
    pub name: String,
    pub token: String,
    /// Command names, or "*" for all but `pay`.
    pub commands: Vec<String>,
    /// Avatars (or groups, for objects deeded to one) it is meant for.
    #[serde(default)]
    pub owners: Vec<Uuid>,
    /// Addresses it may be used from without belonging to an avatar.
    #[serde(default)]
    pub hosts: Vec<IpAddr>,
}

/// Who asks, as far as the transport knows.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Sender {
    /// By instant message: an avatar, or the owner of an object.
    Grid(Uuid),
    /// By HTTP, with the owner the request claims.
    Web { address: IpAddr, claimed_owner: Option<Uuid> },
}

/// A caller that may use the API.
#[derive(Debug, Clone, PartialEq)]
pub struct Caller {
    /// Index of the token.
    token: usize,
    pub name: String,
    /// Somebody vouches for who it is.
    vouched: bool,
    /// The avatar it acts for, when the grid said so.
    owner: Option<Uuid>,
}

struct Key {
    secret: String,
    token: usize,
    owner: Uuid,
    until: Instant,
}

pub struct Access {
    tokens: Vec<Token>,
    keys: Vec<Key>,
}

/// Takes as long whichever character differs.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0, |all, (a, b)| std::hint::black_box(all | (a ^ b))) == 0
}

impl Access {
    pub fn new(tokens: Vec<Token>, known: &[&str]) -> Result<Access, String> {
        for (i, token) in tokens.iter().enumerate() {
            let wrong = |what: &str| Err(format!("token {:?}: {what}", token.name));
            if token.token.len() < SHORTEST_SECRET {
                return wrong(&format!("it must have at least {SHORTEST_SECRET} characters"));
            }
            if tokens[..i].iter().any(|other| other.token == token.token) {
                return wrong("another one is the same");
            }
            if token.owners.is_empty() && token.hosts.is_empty() {
                return wrong("name the avatars it is for in `owners`, or the addresses in `hosts`");
            }
            if let Some(command) = token.commands.iter().find(|c| *c != "*" && !known.contains(&c.as_str())) {
                return wrong(&format!("there is no command {command:?}"));
            }
        }
        Ok(Access { tokens, keys: Vec::new() })
    }

    pub fn identify(&self, secret: &str, sender: Sender, now: Instant) -> Option<Caller> {
        let mut found = None;
        for (i, token) in self.tokens.iter().enumerate() {
            if same(&token.token, secret) {
                found = Some(i);
            }
        }
        if let Some(i) = found {
            let token = &self.tokens[i];
            let (vouched, owner) = match sender {
                Sender::Grid(owner) if token.owners.contains(&owner) => (true, Some(owner)),
                Sender::Web { address, .. } if token.hosts.contains(&address) => (true, None),
                Sender::Web {
                    claimed_owner: Some(owner),
                    ..
                } if token.owners.contains(&owner) => (false, None),
                _ => return None,
            };
            return Some(Caller {
                token: i,
                name: token.name.clone(),
                vouched,
                owner,
            });
        }
        let Sender::Web { claimed_owner, .. } = sender else {
            return None;
        };
        let key = self.keys.iter().find(|key| same(&key.secret, secret) && now < key.until)?;
        if claimed_owner.is_some_and(|owner| owner != key.owner) {
            return None;
        }
        Some(Caller {
            token: key.token,
            name: self.tokens[key.token].name.clone(),
            vouched: true,
            owner: Some(key.owner),
        })
    }

    /// Why this caller may not use a command.
    pub fn refusal(&self, caller: &Caller, command: &str) -> Option<String> {
        if !self.lists(caller, command) {
            return Some(format!("this token does not permit {command}"));
        }
        if SENSITIVE.contains(&command) && !caller.vouched {
            return Some(format!("{command} needs proof of who asks: send `authorize` by IM first"));
        }
        None
    }

    fn lists(&self, caller: &Caller, command: &str) -> bool {
        self.tokens[caller.token]
            .commands
            .iter()
            .any(|c| c == command || c == "*" && !SENSITIVE.contains(&command))
    }

    pub fn permitted<'a>(&self, caller: &Caller, commands: &[&'a str]) -> Vec<&'a str> {
        commands.iter().filter(|c| self.lists(caller, c)).copied().collect()
    }

    /// Lets a key stand for this caller over HTTP.
    pub fn authorize(&mut self, caller: &Caller, secret: &str, now: Instant) -> Result<(), String> {
        let Some(owner) = caller.owner else {
            return Err("authorize works by instant message only".into());
        };
        if secret.len() < SHORTEST_SECRET {
            return Err(format!("the key must have at least {SHORTEST_SECRET} characters"));
        }
        if self.tokens.iter().any(|token| same(&token.token, secret)) {
            return Err("the key must not be a token".into());
        }
        self.keys.retain(|key| now < key.until && key.secret != secret);
        if self.keys.len() == MOST_KEYS {
            self.keys.remove(0);
        }
        self.keys.push(Key {
            secret: secret.to_owned(),
            token: caller.token,
            owner,
            until: now + KEY_LIFE,
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "0123456789abcdef0123456789abcdef";
    const KEY: &str = "ffffffffffffffffffffffffffffffff";
    const OWNER: Uuid = Uuid::from_u128(7);

    fn token() -> Token {
        Token {
            name: "test".into(),
            token: TOKEN.into(),
            commands: vec!["*".into(), "pay".into()],
            owners: vec![OWNER],
            hosts: vec!["127.0.0.1".parse().unwrap()],
        }
    }

    fn access() -> Access {
        Access::new(vec![token()], &["sit", "pay"]).unwrap()
    }

    fn web(address: &str, owner: Option<Uuid>) -> Sender {
        Sender::Web {
            address: address.parse().unwrap(),
            claimed_owner: owner,
        }
    }

    #[test]
    fn a_claimed_owner_cannot_pay() {
        let access = access();
        let now = Instant::now();
        let claimed = access.identify(TOKEN, web("10.0.0.1", Some(OWNER)), now).unwrap();
        assert_eq!(access.refusal(&claimed, "sit"), None);
        assert!(access.refusal(&claimed, "pay").is_some());
        for sender in [Sender::Grid(OWNER), web("127.0.0.1", None)] {
            let caller = access.identify(TOKEN, sender, now).unwrap();
            assert_eq!(access.refusal(&caller, "pay"), None);
        }
    }

    #[test]
    fn strangers_are_refused_even_with_the_token() {
        let access = access();
        let stranger = Uuid::from_u128(8);
        for sender in [Sender::Grid(stranger), web("10.0.0.1", Some(stranger)), web("10.0.0.1", None)] {
            assert_eq!(access.identify(TOKEN, sender, Instant::now()), None);
        }
        assert_eq!(access.identify("", Sender::Grid(OWNER), Instant::now()), None);
    }

    #[test]
    fn a_key_stands_for_who_sent_it() {
        let mut access = access();
        let now = Instant::now();
        let owner = access.identify(TOKEN, Sender::Grid(OWNER), now).unwrap();
        assert!(access.authorize(&owner, "short", now).is_err());
        access.authorize(&owner, KEY, now).unwrap();
        let caller = access.identify(KEY, web("10.0.0.1", Some(OWNER)), now).unwrap();
        assert_eq!(access.refusal(&caller, "pay"), None);
        assert_eq!(access.identify(KEY, web("10.0.0.1", Some(Uuid::from_u128(8))), now), None);
        assert_eq!(access.identify(KEY, web("10.0.0.1", Some(OWNER)), now + KEY_LIFE), None);

        // Only the grid's word starts one.
        for sender in [web("127.0.0.1", None), web("10.0.0.1", Some(OWNER))] {
            let caller = access.identify(TOKEN, sender, now).unwrap();
            assert!(access.authorize(&caller, KEY, now).is_err());
        }
    }

    #[test]
    fn everything_does_not_include_paying() {
        let mut only_star = token();
        only_star.commands = vec!["*".into()];
        let access = Access::new(vec![only_star], &["sit", "pay"]).unwrap();
        let caller = access.identify(TOKEN, Sender::Grid(OWNER), Instant::now()).unwrap();
        assert_eq!(access.permitted(&caller, &["sit", "pay"]), ["sit"]);
    }

    #[test]
    fn careless_tokens_are_refused() {
        let mut for_anyone = token();
        (for_anyone.owners, for_anyone.hosts) = (vec![], vec![]);
        let mut short = token();
        short.token = "secret".into();
        let mut misspelt = token();
        misspelt.commands = vec!["sitt".into()];
        for bad in [vec![for_anyone], vec![short], vec![misspelt], vec![token(), token()]] {
            assert!(Access::new(bad, &["sit", "pay"]).is_err());
        }
    }
}
