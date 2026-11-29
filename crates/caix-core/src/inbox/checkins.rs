//! Private inbox state shared by the server and the owner dashboard builder.
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;
use std::path::Path;
use std::io;

pub const FILE: &str = "checkins";
const FORMAT: &str = "caix-checkins.v1";

pub type Installations = BTreeMap<String, Installation>;

#[derive(Clone)]
pub struct Installation {
    pub joined_at: u64,
    pub last: Option<Checkin>,
}

#[derive(Clone)]
pub struct Checkin {
    pub received_at: u64,
    pub sent_at: u64,
    pub client_version: [u16; 3],
    pub days: BTreeSet<u64>,
}

pub fn read(path: &Path) -> io::Result<Installations> {
    let contents = super::read_state(path)?;
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid check-in state");
    if !contents.ends_with('\n') {
        return Err(invalid());
    }
    let mut lines = contents.lines();
    if lines.next() != Some(FORMAT) {
        return Err(invalid());
    }
    lines.map(|line| {
        let (id, installation) = parse(line).ok_or_else(invalid)?;
        Ok((id.to_owned(), installation))
    }).collect()
}

fn parse(line: &str) -> Option<(&str, Installation)> {
    let mut fields = line.split_ascii_whitespace();
    let id = fields.next().filter(|id| super::is_fingerprint(id))?;
    let joined_at = fields.next()?.parse().ok()?;
    let last = if let Some(received_at) = fields.next() {
        Some(Checkin {
            received_at: received_at.parse().ok()?,
            sent_at: fields.next()?.parse().ok()?,
            client_version: [fields.next()?.parse().ok()?, fields.next()?.parse().ok()?, fields.next()?.parse().ok()?],
            days: fields.map(|day| day.parse()).collect::<Result<_, _>>().ok()?,
        })
    } else {
        None
    };
    Some((id, Installation { joined_at, last }))
}

pub fn encode(installations: &Installations) -> String {
    let mut contents = format!("{FORMAT}\n");
    for (id, installation) in installations {
        write!(contents, "{id} {}", installation.joined_at).unwrap();
        if let Some(last) = &installation.last {
            let [major, minor, patch] = last.client_version;
            write!(contents, " {} {} {major} {minor} {patch}", last.received_at, last.sent_at).unwrap();
            for day in &last.days {
                write!(contents, " {day}").unwrap();
            }
        }
        contents.push('\n');
    }
    contents
}
