//! The console's commands, one per line.

use aurora_net::ChatType;
use uuid::Uuid;

pub const HELP: &str = "\
text                 say it in local chat (start with // to say a leading /)
/shout text          /whisper text
/ch N text           say it on channel N
/im UUID text        send an instant message
/r text              reply to the last instant message
/tp Region/x/y/z     teleport
/where  /stats  /help  /quit";

#[derive(Debug, PartialEq)]
pub enum Command {
    Say { text: String, channel: i32, how: ChatType },
    Im { to: Uuid, text: String },
    Reply(String),
    Teleport { region: String, position: [u32; 3] },
    Where,
    Stats,
    Help,
    Quit,
}

pub fn parse(line: &str) -> Result<Option<Command>, String> {
    let line = line.trim_end_matches(['\r', '\n']);
    if line.trim().is_empty() {
        return Ok(None);
    }
    let say = |text: &str, channel, how| Command::Say {
        text: text.to_owned(),
        channel,
        how,
    };
    if let Some(text) = line.strip_prefix("//") {
        return Ok(Some(say(&format!("/{text}"), 0, ChatType::Normal)));
    }
    let Some(command) = line.strip_prefix('/') else {
        return Ok(Some(say(line, 0, ChatType::Normal)));
    };
    let (name, rest) = command.split_once(' ').unwrap_or((command, ""));
    let rest = rest.trim();
    let needs = |usage: &str| if rest.is_empty() { Err(format!("usage: {usage}")) } else { Ok(()) };
    Ok(Some(match name {
        "shout" => {
            needs("/shout text")?;
            say(rest, 0, ChatType::Shout)
        }
        "whisper" => {
            needs("/whisper text")?;
            say(rest, 0, ChatType::Whisper)
        }
        "ch" => {
            let (channel, text) = rest.split_once(' ').ok_or("usage: /ch N text")?;
            let channel = channel.parse().map_err(|_| format!("not a channel: {channel}"))?;
            say(text.trim(), channel, ChatType::Normal)
        }
        "im" => {
            let (to, text) = rest.split_once(' ').ok_or("usage: /im UUID text")?;
            let to = to.parse().map_err(|_| format!("not a UUID: {to}"))?;
            Command::Im {
                to,
                text: text.trim().to_owned(),
            }
        }
        "r" => {
            needs("/r text")?;
            Command::Reply(rest.to_owned())
        }
        "tp" => {
            let (region, position) = parse_place(rest)?;
            Command::Teleport { region, position }
        }
        "where" => Command::Where,
        "stats" => Command::Stats,
        "help" => Command::Help,
        "quit" => Command::Quit,
        other => return Err(format!("unknown command /{other}, try /help")),
    }))
}

/// "Region/x/y/z"; coordinates left out are the middle of the region.
pub fn parse_place(text: &str) -> Result<(String, [u32; 3]), String> {
    let mut parts = text.split('/');
    let region = parts.next().unwrap_or("").trim().to_owned();
    if region.is_empty() {
        return Err("expected Region/x/y/z".into());
    }
    let mut position = [128, 128, 25];
    for (i, part) in parts.enumerate() {
        let slot = position.get_mut(i).ok_or("expected Region/x/y/z")?;
        *slot = part.trim().parse().map_err(|_| format!("not a coordinate: {part}"))?;
    }
    Ok((region, position))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn say(text: &str, channel: i32, how: ChatType) -> Result<Option<Command>, String> {
        Ok(Some(Command::Say {
            text: text.into(),
            channel,
            how,
        }))
    }

    #[test]
    fn chat() {
        assert_eq!(parse("hello there\n"), say("hello there", 0, ChatType::Normal));
        assert_eq!(parse("//me waves"), say("/me waves", 0, ChatType::Normal));
        assert_eq!(parse("/shout hey"), say("hey", 0, ChatType::Shout));
        assert_eq!(parse("/ch -7 on"), say("on", -7, ChatType::Normal));
        assert_eq!(parse("  \n"), Ok(None));
    }

    #[test]
    fn errors() {
        for bad in [
            "/im nobody hi",
            "/ch x hi",
            "/ch 5",
            "/shout",
            "/nonsense",
            "/tp /1/2/3",
            "/tp A/1/2/3/4",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn places() {
        assert_eq!(parse_place("Da Boom/10/20/30"), Ok(("Da Boom".into(), [10, 20, 30])));
        assert_eq!(parse_place("Ahern"), Ok(("Ahern".into(), [128, 128, 25])));
    }
}
