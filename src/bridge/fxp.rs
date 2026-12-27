//! Direct transfers between two explicitly enrolled plain FTP accounts.
//! Never accept a data host or an arbitrary command from a task or FTP reply.
use super::{
    child, err, parse_remote, reserved, roots::Connections, Client, Control, Job, Tree, STALE,
};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    net::{TcpStream, ToSocketAddrs},
    path::PathBuf,
    time::{Duration, Instant},
};

type Result<T> = std::result::Result<T, String>;
const PROFILE: &str =
    "FXP 仅适用于两个均勾选「允许 FXP 直传」的明文 FTP 连接，请检查连接或关闭 FXP";
const IO: &str = "FXP 控制连接中断，请检查两台服务器及防火墙";
const UNSUPPORTED: &str = "服务器拒绝 FXP，请检查直传、EPSV、EPRT 及目录权限，或关闭 FXP";
const INVALID: &str = "FXP 服务器响应无效，已停止以保护文件";

#[derive(Serialize, Deserialize)]
struct Profile {
    schema_version: u32,
    id: String,
    name: String,
    host: String,
    port: u16,
    user: String,
    password: String,
}

fn path(client: &Client, id: &str) -> PathBuf {
    client.config.with_file_name(format!("ftp-{id}.dpapi"))
}
pub(super) fn remove(client: &Client, id: &str) -> Result<()> {
    match fs::remove_file(path(client, id)) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        _ => Err("连接已移除，但未能清除 FXP 加密文件，请检查数据目录权限".into()),
    }
}
pub(super) struct Registration {
    pub(super) id: String,
    temporary: Option<PathBuf>,
}
impl Drop for Registration {
    fn drop(&mut self) {
        if let Some(path) = self.temporary.take() {
            let _ = fs::remove_file(path);
        }
    }
}
impl Registration {
    pub(super) fn prepare(client: &Client, settings: &mut serde_json::Value) -> Result<Self> {
        let mut bytes = [0u8; 16];
        getrandom::fill(&mut bytes).map_err(|_| PROFILE)?;
        let id = bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
        let parameter = |key: &str| {
            settings["parameters"][key]
                .as_str()
                .map(str::to_owned)
                .ok_or(PROFILE)
        };
        let profile = Profile {
            schema_version: 1,
            id: id.clone(),
            name: settings["name"].as_str().ok_or(PROFILE)?.into(),
            host: parameter("host")?,
            port: parameter("port")?.parse().map_err(|_| PROFILE)?,
            user: parameter("user")?,
            password: parameter("pass")?,
        };
        let encoded = serde_json::to_vec(&profile).map_err(|_| PROFILE)?;
        let data = crate::platform::protect(&encoded, true)?;
        if data.len() > 65536 {
            return Err(PROFILE.into());
        }
        let temporary = path(client, &id);
        crate::store::atomic(&temporary, &data)
            .map_err(|_| "无法保存 FXP 配置，请检查数据目录权限")?;
        settings["parameters"]["description"] = serde_json::json!(format!("FileFlow-FXP-{id}"));
        Ok(Self {
            id,
            temporary: Some(temporary),
        })
    }
    pub(super) fn commit(mut self) {
        self.temporary = None;
    }
}

struct Endpoint {
    profile: Profile,
    base: String,
}
impl Endpoint {
    fn load(client: &Client, accounts: &Connections, address: &str) -> Result<Self> {
        let (name, base) = parse_remote(address, &accounts.names())?;
        if reserved(base) || base.starts_with("//") {
            return Err(PROFILE.into());
        }
        let id = accounts.fxp(name).ok_or(PROFILE)?;
        let file = path(client, id);
        if !fs::symlink_metadata(&file).is_ok_and(|m| m.is_file() && m.len() <= 65536) {
            return Err(PROFILE.into());
        }
        let decrypted = crate::platform::protect(&fs::read(file).map_err(|_| PROFILE)?, false)?;
        let profile: Profile = serde_json::from_slice(&decrypted).map_err(|_| PROFILE)?;
        if profile.schema_version != 1 || profile.name != name || profile.id != id {
            return Err(PROFILE.into());
        }
        Ok(Self {
            profile,
            base: base.into(),
        })
    }
    fn file(&self, name: &str) -> String {
        if self.base.is_empty() {
            name.into()
        } else {
            child(&self.base, name)
        }
    }
}

pub(super) struct Pair([Endpoint; 2]);
impl Pair {
    pub(super) fn load(client: &Client, accounts: &Connections, job: &Job) -> Result<Self> {
        let a = Endpoint::load(client, accounts, &job.source)?;
        let b = Endpoint::load(client, accounts, &job.target)?;
        if a.profile.id == b.profile.id
            || (a.profile.host.eq_ignore_ascii_case(&b.profile.host)
                && a.profile.port == b.profile.port)
        {
            return Err("FXP 需要两台不同的 FTP 服务器".into());
        }
        Ok(Self([a, b]))
    }
    pub(super) fn transfer(
        &self,
        tree: &Tree,
        names: &[&str],
        reverse: bool,
        generation: &str,
        workers: usize,
        c: &Control,
    ) -> Result<i32> {
        let from = usize::from(reverse);
        let to = 1 - from;
        let errors = c.progress().3;
        c.parallel(
            names.len(),
            workers.min(8),
            || None,
            |i, sessions: &mut Option<[Session; 2]>| {
                let name = names[i];
                let entry = &tree[&name.to_uppercase()];
                let Some(source) = &entry.files[from] else {
                    return Some(Err(STALE.into()));
                };
                c.begin_action(name, source.0, "FTP 直传");
                let result = (|| -> Result<()> {
                    if sessions.is_none() {
                        *sessions = Some([
                            Session::open(&self.0[from].profile, c)?,
                            Session::open(&self.0[to].profile, c)?,
                        ]);
                    }
                    let [sender, receiver] = sessions.as_mut().ok_or(IO)?;
                    let dest = &self.0[to];
                    let tmp = dest.file(&format!(
                        ".FileFlowParts/{:016x}-{:016x}.part",
                        getrandom::u64().map_err(|_| IO)?,
                        getrandom::u64().map_err(|_| IO)?
                    ));
                    let item = Transfer {
                        src: self.0[from].file(name),
                        dst: dest.file(name),
                        tmp,
                        archive: dest.file(&child(generation, name)),
                        expected: source,
                        old: entry.files[to].as_ref(),
                    };
                    item.run(sender, receiver, c)?;
                    c.add(source.0);
                    Ok(())
                })();
                if result.is_err() {
                    *sessions = None;
                }
                Some(result)
            },
        )?;
        if c.progress().3 != errors {
            return Err("FXP 直传失败，未执行后续隔离，请查看失败明细".into());
        }
        Ok(0)
    }
}

struct Session(BufReader<TcpStream>);
impl Session {
    fn open(profile: &Profile, c: &Control) -> Result<Self> {
        c.check().map_err(err)?;
        let addrs = (profile.host.as_str(), profile.port)
            .to_socket_addrs()
            .map_err(|_| IO)?;
        let mut stream = None;
        for addr in addrs.take(4) {
            c.check().map_err(err)?;
            if let Ok(s) = TcpStream::connect_timeout(&addr, Duration::from_secs(5)) {
                stream = Some(s);
                break;
            }
        }
        let stream = stream.ok_or(IO)?;
        stream
            .set_read_timeout(Some(Duration::from_millis(300)))
            .map_err(|_| IO)?;
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .map_err(|_| IO)?;
        let mut session = Self(BufReader::new(stream));
        session.reply(c, 30, &[220])?;
        if session.send("USER", &profile.user, c, &[230, 331])?.0 == 331 {
            session.send("PASS", &profile.password, c, &[230])?;
        }
        session.send("TYPE", "I", c, &[200])?;
        Ok(session)
    }
    fn reply(&mut self, c: &Control, timeout: u64, allowed: &[u16]) -> Result<(u16, String)> {
        let start = Instant::now();
        let mut multi = None;
        let mut line = Vec::new();
        let mut remaining = 65536;
        loop {
            c.check().map_err(err)?;
            if start.elapsed().as_secs() >= timeout {
                return Err("等待 FXP 服务器超时，请核对服务端传输状态".into());
            }
            let buf = match self.0.fill_buf() {
                Ok(b) if !b.is_empty() => b,
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    continue
                }
                _ => return Err(IO.into()),
            };
            let n = buf
                .iter()
                .position(|b| *b == b'\n')
                .map_or(buf.len(), |i| i + 1);
            if n > remaining {
                return Err(INVALID.into());
            }
            remaining -= n;
            line.extend_from_slice(&buf[..n]);
            self.0.consume(n);
            if !line.ends_with(b"\n") {
                continue;
            }
            let code = std::str::from_utf8(line.get(..3).unwrap_or_default())
                .ok()
                .and_then(|s| s.parse::<u16>().ok());
            if multi.is_some() && (code != multi || line.get(3) != Some(&b' ')) {
                line.clear();
                continue;
            }
            let code = code.ok_or(INVALID)?;
            if line.get(3) == Some(&b'-') {
                multi = Some(code);
                line.clear();
                continue;
            }
            if !allowed.contains(&code) {
                return Err(format!("{UNSUPPORTED}（FTP {code}）"));
            }
            let text = String::from_utf8_lossy(&line[3..]).trim().to_owned();
            return Ok((code, text));
        }
    }
    fn send(
        &mut self,
        verb: &'static str,
        arg: &str,
        c: &Control,
        allowed: &[u16],
    ) -> Result<(u16, String)> {
        c.check().map_err(err)?;
        if arg.chars().any(char::is_control) || arg.len() > 4096 {
            return Err(super::INVALID.into());
        }
        let stream = self.0.get_mut();
        stream.write_all(verb.as_bytes()).map_err(|_| IO)?;
        if !arg.is_empty() {
            stream
                .write_all(b" ")
                .and_then(|_| stream.write_all(arg.as_bytes()))
                .map_err(|_| IO)?;
        }
        stream.write_all(b"\r\n").map_err(|_| IO)?;
        self.reply(c, 30, allowed)
    }
    fn mkdirs(&mut self, file: &str, c: &Control) -> Result<()> {
        for (i, _) in file.match_indices('/').filter(|(index, _)| *index > 0) {
            self.send("MKD", &file[..i], c, &[250, 257, 550])?;
        }
        Ok(())
    }
    fn check(
        &mut self,
        file: &str,
        expected: Option<&(u64, String)>,
        c: &Control,
    ) -> Result<String> {
        let (code, text) = self.send("SIZE", file, c, &[213, 550])?;
        let Some((size, time)) = expected else {
            if code != 550 {
                return Err(STALE.into());
            }
            return Ok(String::new());
        };
        if code != 213 || text.parse::<u64>().ok() != Some(*size) {
            return Err(STALE.into());
        }
        let (_, timestamp) = self.send("MDTM", file, c, &[213])?;
        let digits = timestamp.split('.').next().ok_or(INVALID)?;
        if digits.len() != 14 || !digits.bytes().all(|n| n.is_ascii_digit()) {
            return Err(INVALID.into());
        }
        let utc = format!(
            "{}-{}-{}T{}:{}:{}Z",
            &digits[..4],
            &digits[4..6],
            &digits[6..8],
            &digits[8..10],
            &digits[10..12],
            &digits[12..14]
        );
        if super::mtime_order(time, &utc, [false, false]) != Some(std::cmp::Ordering::Equal) {
            return Err(STALE.into());
        }
        Ok(digits.to_owned())
    }
    fn rename(&mut self, from: &str, to: &str, c: &Control) -> Result<()> {
        self.send("RNFR", from, c, &[350])?;
        self.send("RNTO", to, c, &[250])?;
        Ok(())
    }
}

struct Transfer<'a> {
    src: String,
    dst: String,
    tmp: String,
    archive: String,
    expected: &'a (u64, String),
    old: Option<&'a (u64, String)>,
}
impl Transfer<'_> {
    fn run(&self, s: &mut Session, d: &mut Session, c: &Control) -> Result<()> {
        let sender = s.0.get_ref().peer_addr().map_err(|_| IO)?;
        let receiver = d.0.get_ref().peer_addr().map_err(|_| IO)?;
        if sender == receiver || sender.is_ipv4() != receiver.is_ipv4() {
            return Err(PROFILE.into());
        }
        let time = s.check(&self.src, Some(self.expected), c)?;
        d.mkdirs(&self.dst, c)?;
        d.mkdirs(&self.tmp, c)?;
        d.check(&self.dst, self.old, c)?;
        d.check(&self.tmp, None, c)?;
        // EPSV supplies a port only. Bind the data path to the exact peer of
        // the authenticated target control connection. Never use PASV's host.
        let (_, info) = d.send("EPSV", "", c, &[229])?;
        let port = info
            .split_once("(|||")
            .and_then(|(_, v)| v.split_once("|)"))
            .and_then(|(n, _)| n.parse::<u16>().ok())
            .filter(|p| *p >= 1024 && *p != receiver.port())
            .ok_or(INVALID)?;
        let family = if receiver.is_ipv4() { 1 } else { 2 };
        s.send(
            "EPRT",
            &format!("|{family}|{}|{port}|", receiver.ip()),
            c,
            &[200],
        )?;
        d.send("STOR", &self.tmp, c, &[125, 150])?;
        s.send("RETR", &self.src, c, &[125, 150])?;
        s.reply(c, 3600, &[226, 250])?;
        d.reply(c, 3600, &[226, 250])?;
        s.check(&self.src, Some(self.expected), c)?;
        d.send("MFMT", &format!("{time} {}", self.tmp), c, &[213, 250])?;
        d.check(&self.tmp, Some(self.expected), c)?;
        if self.old.is_some() {
            d.mkdirs(&self.archive, c)?;
            d.check(&self.archive, None, c)?;
        }
        d.check(&self.dst, self.old, c)?;
        if self.old.is_some() {
            d.rename(&self.dst, &self.archive, c)?;
        }
        if let Err(e) = d.rename(&self.tmp, &self.dst, c) {
            if self.old.is_some() {
                // Only restore after an explicit rejection. A lost reply can
                // mean publication succeeded, so never overwrite a new file.
                if e.contains("（FTP ")
                    && d.check(&self.dst, None, c).is_ok()
                    && d.rename(&self.archive, &self.dst, c).is_ok()
                {
                    return Err(e);
                }
                return Err(format!("{e}，旧文件保留在目标 .FileFlowTrash 版本区"));
            }
            return Err(e);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Read, net::TcpListener, thread};
    const DATA: &[u8] = b"new";
    const STAMP: &str = "2026-12-25T10:30:45Z";
    fn endpoint(listener: &TcpListener) -> Endpoint {
        Endpoint {
            base: "dir".into(),
            profile: Profile {
                id: "test".into(),
                schema_version: 1,
                name: "loopback".into(),
                host: "127.0.0.1".into(),
                port: listener.local_addr().unwrap().port(),
                user: "guest".into(),
                password: "fixture".into(),
            },
        }
    }
    fn login(listener: TcpListener) -> BufReader<TcpStream> {
        let mut reader = BufReader::new(listener.accept().unwrap().0);
        reader
            .get_ref()
            .set_read_timeout(Some(Duration::from_secs(8)))
            .unwrap();
        reader
            .get_mut()
            .write_all(b"220-Welcome\r\n220 ready\r\n")
            .unwrap();
        expect(&mut reader, "USER guest", "331 password");
        expect(&mut reader, "PASS fixture", "230 ready");
        expect(&mut reader, "TYPE I", "200 binary");
        reader
    }
    fn expect(reader: &mut BufReader<TcpStream>, command: &str, reply: &str) {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert_eq!(line.trim_end(), command);
        writeln!(reader.get_mut(), "{reply}\r").unwrap();
    }
    #[test]
    fn fxp_server_to_server_and_unchanged_target_on_incomplete_transfer() {
        for success in [true, false] {
            let listen = || TcpListener::bind("127.0.0.1:0").unwrap();
            let a = listen();
            let b = listen();
            let channel = listen();
            let addr = channel.local_addr().unwrap();
            let src = endpoint(&a);
            let dst = endpoint(&b);
            let sender = thread::spawn(move || {
                let mut s = login(a);
                expect(&mut s, "SIZE dir/file", "213 3");
                expect(&mut s, "MDTM dir/file", "213 20261225103045");
                expect(
                    &mut s,
                    &format!("EPRT |1|127.0.0.1|{}|", addr.port()),
                    "200 ready",
                );
                expect(&mut s, "RETR dir/file", "150 sending");
                TcpStream::connect(addr).unwrap().write_all(DATA).unwrap();
                s.get_mut().write_all(b"226 done\r\n").unwrap();
                expect(&mut s, "SIZE dir/file", "213 3");
                expect(&mut s, "MDTM dir/file", "213 20261225103045");
            });
            let receiver = thread::spawn(move || {
                let mut s = login(b);
                expect(&mut s, "MKD dir", "550 exists");
                expect(&mut s, "MKD dir", "550 exists");
                expect(&mut s, "MKD dir/.FileFlowParts", "257 made");
                expect(&mut s, "SIZE dir/file", "213 6");
                expect(&mut s, "MDTM dir/file", "213 20261225103045");
                expect(&mut s, "SIZE dir/.FileFlowParts/random", "550 missing");
                expect(&mut s, "EPSV", &format!("229 (|||{}|)", addr.port()));
                expect(&mut s, "STOR dir/.FileFlowParts/random", "150 receiving");
                let mut received = Vec::new();
                channel
                    .accept()
                    .unwrap()
                    .0
                    .read_to_end(&mut received)
                    .unwrap();
                assert_eq!(received, DATA);
                s.get_mut().write_all(b"226 done\r\n").unwrap();
                expect(
                    &mut s,
                    "MFMT 20261225103045 dir/.FileFlowParts/random",
                    "213 ok",
                );
                expect(
                    &mut s,
                    "SIZE dir/.FileFlowParts/random",
                    if success { "213 3" } else { "213 1" },
                );
                if !success {
                    let mut line = String::new();
                    assert_eq!(s.read_line(&mut line).unwrap_or_default(), 0);
                    return;
                }
                expect(
                    &mut s,
                    "MDTM dir/.FileFlowParts/random",
                    "213 20261225103045",
                );
                expect(&mut s, "MKD dir", "550 exists");
                expect(&mut s, "MKD dir/.FileFlowTrash", "257 ok");
                expect(&mut s, "SIZE dir/.FileFlowTrash/old", "550 missing");
                expect(&mut s, "SIZE dir/file", "213 6");
                expect(&mut s, "MDTM dir/file", "213 20261225103045");
                expect(&mut s, "RNFR dir/file", "350 ok");
                expect(&mut s, "RNTO dir/.FileFlowTrash/old", "250 ok");
                expect(&mut s, "RNFR dir/.FileFlowParts/random", "350 ok");
                expect(&mut s, "RNTO dir/file", "250 ok");
            });
            let ctrl = Control::default();
            let item = Transfer {
                src: "dir/file".into(),
                dst: "dir/file".into(),
                tmp: "dir/.FileFlowParts/random".into(),
                archive: "dir/.FileFlowTrash/old".into(),
                expected: &(3, STAMP.into()),
                old: Some(&(6, STAMP.into())),
            };
            let mut s = Session::open(&src.profile, &ctrl).unwrap();
            let mut d = Session::open(&dst.profile, &ctrl).unwrap();
            let result = item.run(&mut s, &mut d, &ctrl);
            drop((s, d));
            sender.join().unwrap();
            receiver.join().unwrap();
            if success {
                result.unwrap();
            } else {
                assert_eq!(result.unwrap_err(), STALE);
            }
        }
    }
}
