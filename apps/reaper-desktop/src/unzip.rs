//! Extracting .zip files, for where the system has no program for it (the live USB, the VM).
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

const MAX_FILES: usize = 100_000;
/// A small zip can claim to hold endless data.
const MAX_OUT: u64 = 16 << 30;

pub fn is_zip(p: &Path) -> bool { p.extension().and_then(|e| e.to_str()).map_or(false, |e| e.eq_ignore_ascii_case("zip")) }

fn open(p: &Path) -> Result<zip::ZipArchive<std::io::BufReader<std::fs::File>>, String> {
    let f = std::fs::File::open(p).map_err(|e| e.to_string())?;
    zip::ZipArchive::new(std::io::BufReader::new(f)).map_err(|_| crate::i18n::tr("This zip file is damaged, or wasn't downloaded completely.").to_string())
}
fn read_err(e: zip::result::ZipError) -> String {
    match e {
        zip::result::ZipError::UnsupportedArchive(m) if m.to_lowercase().contains("password") => crate::i18n::tr("This zip file is protected with a password. Anarchia can't open those.").into(),
        e => e.to_string(),
    }
}

/// Extract into a new folder next to the zip, named after it. `done` counts bytes.
pub fn extract(p: &Path, done: &AtomicU64) -> Result<PathBuf, String> {
    let mut z = open(p)?;
    if z.len() > MAX_FILES { return Err(crate::i18n::tr("This zip file holds too much.").into()); }
    let dir = free_name(p.parent().unwrap_or(Path::new(".")), &p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "zip".into()));
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let r = extract_into(&mut z, &dir, done);
    if let Err(e) = r { let _ = std::fs::remove_dir_all(&dir); return Err(e); }
    Ok(dir)
}
fn extract_into<R: Read + std::io::Seek>(z: &mut zip::ZipArchive<R>, dir: &Path, done: &AtomicU64) -> Result<(), String> {
    let mut left = MAX_OUT;
    for i in 0..z.len() {
        let mut f = z.by_index(i).map_err(read_err)?;
        // Names that point outside the folder, and links, are left out.
        let Some(name) = f.enclosed_name() else { continue };
        if f.is_symlink() { continue; }
        let to = dir.join(name);
        if f.is_dir() { std::fs::create_dir_all(&to).map_err(|e| e.to_string())?; continue; }
        if let Some(d) = to.parent() { std::fs::create_dir_all(d).map_err(|e| e.to_string())?; }
        let mut out = std::fs::OpenOptions::new().write(true).create_new(true).open(&to).map_err(|e| format!("{}: {e}", to.display()))?;
        let mut buf = vec![0u8; 256 * 1024];
        loop {
            let n = f.read(&mut buf).map_err(|e| e.to_string())?;
            if n == 0 { break; }
            left = left.checked_sub(n as u64).ok_or_else(|| crate::i18n::tr("This zip file holds too much.").to_string())?;
            out.write_all(&buf[..n]).map_err(|e| e.to_string())?;
            done.fetch_add(n as u64, Relaxed);
        }
    }
    Ok(())
}
/// `name`, or `name (2)`, ... whichever isn't there yet.
fn free_name(dir: &Path, name: &str) -> PathBuf {
    let mut p = dir.join(name);
    let mut n = 2;
    while p.exists() { p = dir.join(format!("{name} ({n})")); n += 1; }
    p
}

/// The web pages in a zip between these sizes, one after another, until `f` takes one.
pub fn find_page<T>(p: &Path, min: u64, max: u64, mut f: impl FnMut(Vec<u8>) -> Option<T>) -> Result<Option<T>, String> {
    let mut z = open(p)?;
    for i in 0..z.len().min(5000) {
        let e = match z.by_index(i) { Ok(e) => e, Err(zip::result::ZipError::UnsupportedArchive(m)) if m.to_lowercase().contains("password") => return Err(read_err(zip::result::ZipError::UnsupportedArchive(m))), Err(_) => continue };
        let n = e.name().to_lowercase();
        if !(n.ends_with(".html") || n.ends_with(".htm")) || !(min..max).contains(&e.size()) { continue; }
        let mut b = Vec::new();
        if e.take(max).read_to_end(&mut b).is_err() { continue; }
        if let Some(t) = f(b) { return Ok(Some(t)); }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn make(p: &Path, files: &[(&str, &[u8])]) {
        let mut z = zip::ZipWriter::new(std::fs::File::create(p).unwrap());
        for (n, b) in files { z.start_file(*n, zip::write::SimpleFileOptions::default()).unwrap(); z.write_all(b).unwrap(); }
        z.finish().unwrap();
    }
    #[test]
    fn extracts_next_to_the_zip_and_never_outside() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("in").join("game.zip");
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        make(&p, &[("a/page.html", &[b'x'; 5000]), ("read me.txt", b"hi"), ("../../evil.txt", b"no")]);
        let n = AtomicU64::new(0);
        let out = extract(&p, &n).unwrap();
        assert_eq!(out, p.with_file_name("game"));
        assert_eq!(std::fs::read(out.join("a/page.html")).unwrap(), [b'x'; 5000]);
        assert_eq!(std::fs::read(out.join("read me.txt")).unwrap(), b"hi");
        assert!(!d.path().join("evil.txt").exists() && !p.with_file_name("evil.txt").exists());
        assert_eq!(n.load(Relaxed), 5002);
        assert_eq!(extract(&p, &n).unwrap(), p.with_file_name("game (2)"), "what was there stays");
        assert_eq!(find_page(&p, 100, 10_000, |b| Some(b.len())).unwrap(), Some(5000));
        assert_eq!(find_page(&p, 6000, 10_000, |b| Some(b.len())).unwrap(), None);
        std::fs::write(&p, b"PK not really").unwrap();
        assert!(extract(&p, &n).is_err());
    }
}
