//! Messages between `zed-term attach`, `zed-term stop` and `zed-term keep`
//! over the keeper's socket: a type byte, the payload's length as a
//! big-endian u32, and the payload. Text payloads put their fields on lines
//! of their own.

use std::io::{self, Read, Write};

/// Both ends are the same program file, so this changes only when the
/// format does, and a keeper refuses a client of another version.
pub const VERSION: u32 = 2;

/// More than any snapshot frame or input a client sends at once.
const LARGEST: usize = 16 << 20;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Size {
    pub columns: u16,
    pub lines: u16,
    /// The terminal's size in pixels, for programs that ask for it.
    pub width: u16,
    pub height: u16,
}

impl Size {
    /// A tab Zed hasn't drawn yet has a terminal of 0 by 0, the size a
    /// terminal has until someone sets one: it doesn't know its size.
    pub fn is_known(&self) -> bool {
        self.columns > 0 && self.lines > 0
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Hello {
    pub version: u32,
    pub size: Size,
    /// The tab opened from a click: it shows the terminal even when another
    /// tab does.
    pub take: bool,
    /// The Zed installation the tab is in, the Zed process, and the tab.
    pub install: String,
    pub process: String,
    pub tab: String,
    /// The tab's `SSH_AUTH_SOCK`, empty without one.
    pub agent: String,
    /// The Claude session the tab is for, empty for any: a keeper of a plain
    /// Claude that shows another one by now answers `Moved`.
    pub session: String,
}

/// What `zed-term stop` asks of a keeper. Each condition that is given
/// has to hold, or the keeper answers `NotStopped` with the reason.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Stop {
    /// Only while no command runs in front of the shell and no tab of
    /// another Zed installation is connected.
    pub only_for: Option<String>,
    /// Only while Claude shows this session (`moved` otherwise).
    pub session: String,
    /// Only while Claude is idle (`busy` otherwise).
    pub idle: bool,
    /// Only while every connected tab is one of these (`shown` otherwise).
    pub tabs: Option<Vec<String>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Message {
    Hello(Hello),
    Input(Vec<u8>),
    Resize(Size),
    TakeOver,
    Stop(Stop),
    Output(Vec<u8>),
    /// Another tab shows the terminal now; a note says why when it isn't
    /// that.
    Watching(String),
    /// The tab shows the terminal now, which the keeper gave it by itself,
    /// as when its owner went: what it types goes to the shell.
    Showing,
    Exit(i32),
    Stopped,
    NotStopped(String),
    Refused(String),
    /// The keeper's Claude shows another session than the tab's Hello named.
    Moved,
}

impl Message {
    fn kind(&self) -> u8 {
        match self {
            Message::Hello(_) => 1,
            Message::Input(_) => 2,
            Message::Resize(_) => 3,
            Message::TakeOver => 4,
            Message::Stop(_) => 5,
            Message::Output(_) => 11,
            Message::Watching(_) => 12,
            Message::Showing => 17,
            Message::Exit(_) => 13,
            Message::Stopped => 14,
            Message::NotStopped(_) => 15,
            Message::Refused(_) => 16,
            Message::Moved => 18,
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        let payload = match self {
            Message::Hello(hello) => {
                let version = hello.version.to_string();
                let size = size_text(hello.size);
                let mut fields = vec![
                    version.as_str(),
                    &size,
                    if hello.take { "1" } else { "0" },
                    &hello.install,
                    &hello.process,
                    &hello.tab,
                    &hello.agent,
                ];
                // Without a session it is the Hello of version 1, which a
                // keeper of that version reads, and refuses for its version
                // with words for the tab.
                if !hello.session.is_empty() {
                    fields.push(&hello.session);
                }
                text(&fields)
            }
            Message::Input(bytes) | Message::Output(bytes) => bytes.clone(),
            Message::Resize(size) => size_text(*size).into_bytes(),
            Message::TakeOver | Message::Stopped | Message::Showing | Message::Moved => Vec::new(),
            Message::Stop(stop) => {
                let only_for = stop.only_for.as_deref().unwrap_or_default();
                if stop.session.is_empty() && !stop.idle && stop.tabs.is_none() {
                    // As before version 2, which a keeper of that version
                    // still takes: `zed-term stop` asks without a Hello.
                    only_for.as_bytes().to_vec()
                } else {
                    let tabs = match &stop.tabs {
                        Some(tabs) => format!("={}", tabs.join(",")),
                        None => "-".to_string(),
                    };
                    text(&[
                        only_for,
                        &stop.session,
                        if stop.idle { "1" } else { "0" },
                        &tabs,
                    ])
                }
            }
            Message::Watching(note) | Message::NotStopped(note) | Message::Refused(note) => {
                note.clone().into_bytes()
            }
            Message::Exit(code) => code.to_string().into_bytes(),
        };
        let mut bytes = Vec::with_capacity(payload.len() + 5);
        bytes.push(self.kind());
        bytes.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        bytes.extend_from_slice(&payload);
        bytes
    }

    fn decode(kind: u8, payload: Vec<u8>) -> io::Result<Message> {
        let text = || String::from_utf8(payload.clone()).map_err(|_| invalid("not UTF-8"));
        Ok(match kind {
            1 => {
                let text = text()?;
                let fields: Vec<&str> = text.split('\n').collect();
                // A tab of version 1 sends no session; it gets `Refused` for
                // its version.
                let (version, size, take, install, process, tab, agent, session) = match fields[..]
                {
                    [version, size, take, install, process, tab, agent] => {
                        (version, size, take, install, process, tab, agent, "")
                    }
                    [version, size, take, install, process, tab, agent, session] => {
                        (version, size, take, install, process, tab, agent, session)
                    }
                    _ => return Err(invalid("a hello of other fields")),
                };
                Message::Hello(Hello {
                    version: version.parse().map_err(|_| invalid("the version"))?,
                    size: parse_size(size)?,
                    take: take == "1",
                    install: install.to_string(),
                    process: process.to_string(),
                    tab: tab.to_string(),
                    agent: agent.to_string(),
                    session: session.to_string(),
                })
            }
            2 => Message::Input(payload),
            3 => Message::Resize(parse_size(&text()?)?),
            4 => Message::TakeOver,
            5 => {
                let text = text()?;
                let fields: Vec<&str> = text.split('\n').collect();
                let only_for = |text: &str| (!text.is_empty()).then(|| text.to_string());
                Message::Stop(match fields[..] {
                    [install] => Stop {
                        only_for: only_for(install),
                        ..Stop::default()
                    },
                    [install, session, idle, tabs] => Stop {
                        only_for: only_for(install),
                        session: session.to_string(),
                        idle: idle == "1",
                        tabs: tabs.strip_prefix('=').map(|tabs| {
                            tabs.split(',')
                                .filter(|tab| !tab.is_empty())
                                .map(str::to_string)
                                .collect()
                        }),
                    },
                    _ => return Err(invalid("a stop of other fields")),
                })
            }
            11 => Message::Output(payload),
            12 => Message::Watching(text()?),
            13 => Message::Exit(text()?.parse().map_err(|_| invalid("the exit code"))?),
            14 => Message::Stopped,
            15 => Message::NotStopped(text()?),
            16 => Message::Refused(text()?),
            17 => Message::Showing,
            18 => Message::Moved,
            _ => return Err(invalid("an unknown message")),
        })
    }
}

fn text(fields: &[&str]) -> Vec<u8> {
    fields.join("\n").into_bytes()
}

fn size_text(size: Size) -> String {
    format!("{} {} {} {}", size.columns, size.lines, size.width, size.height)
}

fn parse_size(text: &str) -> io::Result<Size> {
    let numbers: Vec<u16> = text
        .split(' ')
        .map(|number| number.parse().map_err(|_| invalid("a size")))
        .collect::<io::Result<_>>()?;
    let [columns, lines, width, height] = numbers[..] else {
        return Err(invalid("a size"));
    };
    Ok(Size {
        columns,
        lines,
        width,
        height,
    })
}

fn invalid(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("zed-term protocol: {what}"))
}

pub fn write(writer: &mut impl Write, message: &Message) -> io::Result<()> {
    writer.write_all(&message.encode())
}

/// The next message, `None` when the other end closed between messages.
pub fn read(reader: &mut impl Read) -> io::Result<Option<Message>> {
    let mut header = [0; 5];
    let mut got = 0;
    while got < header.len() {
        match reader.read(&mut header[got..]) {
            Ok(0) if got == 0 => return Ok(None),
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(read) => got += read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    let length = u32::from_be_bytes([header[1], header[2], header[3], header[4]]) as usize;
    if length > LARGEST {
        return Err(invalid("a message too large"));
    }
    let mut payload = vec![0; length];
    reader.read_exact(&mut payload)?;
    Message::decode(header[0], payload).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_read_back_as_written() {
        let size = Size {
            columns: 80,
            lines: 24,
            width: 800,
            height: 480,
        };
        let messages = [
            Message::Hello(Hello {
                version: VERSION,
                size,
                take: true,
                install: "install".into(),
                process: "process".into(),
                tab: "tab".into(),
                agent: "/tmp/agent".into(),
                session: "0b4f9c1e-2d7a-4e7b-9c3a-6f1d2e3a4b5c".into(),
            }),
            Message::Input(b"echo hi\r".to_vec()),
            Message::Resize(size),
            Message::TakeOver,
            Message::Stop(Stop::default()),
            Message::Stop(Stop {
                only_for: Some("install".into()),
                ..Stop::default()
            }),
            Message::Stop(Stop {
                session: "0b4f9c1e-2d7a-4e7b-9c3a-6f1d2e3a4b5c".into(),
                idle: true,
                tabs: Some(vec!["one".into(), "two".into()]),
                ..Stop::default()
            }),
            Message::Stop(Stop {
                only_for: Some("install".into()),
                tabs: Some(Vec::new()),
                ..Stop::default()
            }),
            Message::Output(vec![0, 255, 27]),
            Message::Watching(String::new()),
            Message::Showing,
            Message::Exit(130),
            Message::Stopped,
            Message::NotStopped("busy".into()),
            Message::Refused("version".into()),
            Message::Moved,
        ];
        let mut bytes = Vec::new();
        for message in &messages {
            write(&mut bytes, message).unwrap();
        }
        let mut reader = bytes.as_slice();
        for message in &messages {
            assert_eq!(read(&mut reader).unwrap().as_ref(), Some(message));
        }
        assert_eq!(read(&mut reader).unwrap(), None);
    }

    #[test]
    fn a_stop_without_conditions_is_the_one_of_version_1() {
        let stop = Message::Stop(Stop {
            only_for: Some("install".into()),
            ..Stop::default()
        });
        assert_eq!(&stop.encode()[5..], b"install");
        assert_eq!(&Message::Stop(Stop::default()).encode()[5..], b"");
    }

    #[test]
    fn a_hello_without_a_session_is_the_one_of_version_1() {
        let hello = Message::Hello(Hello {
            version: VERSION,
            tab: "tab".into(),
            ..Hello::default()
        });
        assert_eq!(&hello.encode()[5..], b"2\n0 0 0 0\n0\n\n\ntab\n");
    }

    #[test]
    fn a_hello_of_version_1_reads_without_a_session() {
        let payload = b"1\n80 24 800 480\n0\ninstall\nprocess\ntab\n".to_vec();
        let Message::Hello(hello) = Message::decode(1, payload).unwrap() else {
            panic!("not a hello");
        };
        assert_eq!(hello.version, 1);
        assert_eq!(hello.tab, "tab");
        assert_eq!(hello.session, "");
    }
}
