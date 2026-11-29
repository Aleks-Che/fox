//! Downloads and stages the Microsoft DirectX 12 Agility SDK redistributable
//! (`D3D12Core.dll` and `d3d12SDKLayers.dll`) next to `victory.exe`.
//!
//! The repository's asset policy (`docs/asset-policy.md`) forbids committing
//! third-party DLLs, so Windows 10 users (and Windows 11 systems whose inbox
//! `D3D12Core.dll` is older than SDK 620) run `cargo xtask agility` to fetch
//! the pinned official NuGet package, verify its SHA-256 digest, and extract
//! the two x64 runtime DLLs into `D3D12\` next to `victory.exe`.

use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, anyhow, bail};

/// Pinned official `Microsoft.Direct3D.D3D12` NuGet release.
/// Must match `D3D12SDKVersion` in `apps/victory/src/main.rs`.
pub const PACKAGE_VERSION: &str = "1.620.2";
pub const SDK_VERSION: u32 = 620;

const NUPKG_NAME: &str = "microsoft.direct3d.d3d12.1.620.2.nupkg";
const NUPKG_URL: &str = "https://api.nuget.org/v3-flatcontainer/microsoft.direct3d.d3d12/1.620.2/microsoft.direct3d.d3d12.1.620.2.nupkg";
const NUPKG_SHA256: &str = "70489669c2bbeaf318b62d72b0ac3e753d521387bfc848c9763791c4e920bfcc";

const DEFAULT_PROFILES: &[&str] = &["release", "diag", "debug"];

struct DllSpec {
    zip_path: &'static str,
    file_name: &'static str,
    sha256: &'static str,
}

const DLLS: &[DllSpec] = &[
    DllSpec {
        zip_path: "build/native/bin/x64/D3D12Core.dll",
        file_name: "D3D12Core.dll",
        sha256: "70a6d47d335b4a15180544c01a35b84474522a369dc582d85fe057313a3aeaa0",
    },
    DllSpec {
        zip_path: "build/native/bin/x64/d3d12SDKLayers.dll",
        file_name: "d3d12SDKLayers.dll",
        sha256: "3140822f550003d322b0a0681e0c40af7364c561296a1d7eeb96b3258c9cd32d",
    },
];

pub fn run(
    root: &Path,
    profiles: Vec<String>,
    dirs: Vec<PathBuf>,
    nupkg: Option<PathBuf>,
) -> Result<()> {
    let destinations = resolve_destinations(root, &profiles, &dirs)?;

    if destinations.iter().all(|dir| is_staged(dir)) {
        println!(
            "agility sdk {PACKAGE_VERSION} (D3D12SDKVersion={SDK_VERSION}): already up to date"
        );
        for dir in &destinations {
            println!("  ok  {}", dir.display());
        }
        return Ok(());
    }

    let archive = load_nupkg(root, nupkg.as_deref())?;

    let mut extracted = Vec::with_capacity(DLLS.len());
    for spec in DLLS {
        let bytes = extract_zip_entry(&archive, spec.zip_path)
            .with_context(|| format!("extracting {} from {NUPKG_NAME}", spec.zip_path))?;
        let actual = sha256_hex(&bytes);
        if actual != spec.sha256 {
            bail!(
                "{} SHA-256 mismatch: expected {}, got {actual}",
                spec.file_name,
                spec.sha256
            );
        }
        extracted.push((spec, bytes));
    }

    println!(
        "agility sdk {PACKAGE_VERSION} (D3D12SDKVersion={SDK_VERSION}): staging DLLs"
    );
    for dest in &destinations {
        std::fs::create_dir_all(dest)
            .with_context(|| format!("creating {}", dest.display()))?;
        let mut updated = 0usize;
        for (spec, bytes) in &extracted {
            let target = dest.join(spec.file_name);
            if file_matches_sha256(&target, spec.sha256) {
                continue;
            }
            write_atomic(&target, bytes)
                .with_context(|| format!("writing {}", target.display()))?;
            updated += 1;
        }
        let status = if updated == 0 { "ok" } else { "staged" };
        println!("  {status:<6} {}", dest.display());
    }

    Ok(())
}

fn resolve_destinations(
    root: &Path,
    profiles: &[String],
    dirs: &[PathBuf],
) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    if profiles.is_empty() && dirs.is_empty() {
        for profile in DEFAULT_PROFILES {
            out.push(root.join("target").join(profile).join("D3D12"));
        }
    } else {
        for profile in profiles {
            validate_profile_name(profile)?;
            out.push(root.join("target").join(profile).join("D3D12"));
        }
        for dir in dirs {
            out.push(dir.join("D3D12"));
        }
    }
    let mut deduped = Vec::with_capacity(out.len());
    for path in out {
        if !deduped.contains(&path) {
            deduped.push(path);
        }
    }
    Ok(deduped)
}

fn validate_profile_name(profile: &str) -> Result<()> {
    let mut components = Path::new(profile).components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(_)), None) => Ok(()),
        _ => bail!("invalid profile name `{profile}` (expected e.g. `release`, `diag`, `debug`)"),
    }
}

fn is_staged(dest: &Path) -> bool {
    DLLS.iter()
        .all(|spec| file_matches_sha256(&dest.join(spec.file_name), spec.sha256))
}

fn file_matches_sha256(path: &Path, expected: &str) -> bool {
    std::fs::read(path).is_ok_and(|bytes| sha256_hex(&bytes) == expected)
}

fn write_atomic(target: &Path, bytes: &[u8]) -> Result<()> {
    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    let tmp = target.with_file_name(format!(".{file_name}.tmp"));
    std::fs::write(&tmp, bytes)?;
    if target.exists() {
        // Windows `rename` refuses to replace an existing file.
        if let Err(err) = std::fs::remove_file(target) {
            let _ = std::fs::remove_file(&tmp);
            return Err(err).context(
                "removing existing DLL (is victory.exe still running?)",
            );
        }
    }
    if let Err(err) = std::fs::rename(&tmp, target) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err.into());
    }
    Ok(())
}

fn load_nupkg(root: &Path, explicit: Option<&Path>) -> Result<Vec<u8>> {
    if let Some(path) = explicit {
        let bytes = std::fs::read(path)
            .with_context(|| format!("reading {}", path.display()))?;
        verify_nupkg(&bytes, path)?;
        return Ok(bytes);
    }

    let cache_dir = root.join("target").join("agility-cache");
    let cached = cache_dir.join(NUPKG_NAME);
    if cached.exists() {
        if let Ok(bytes) = std::fs::read(&cached)
            && sha256_hex(&bytes) == NUPKG_SHA256
        {
            return Ok(bytes);
        }
        let _ = std::fs::remove_file(&cached);
    }

    std::fs::create_dir_all(&cache_dir)
        .with_context(|| format!("creating {}", cache_dir.display()))?;
    let part = cache_dir.join(format!("{NUPKG_NAME}.part"));
    let _ = std::fs::remove_file(&part);

    println!("downloading Microsoft.Direct3D.D3D12 {PACKAGE_VERSION} from NuGet...");
    if let Err(err) = download_file(NUPKG_URL, &part) {
        let _ = std::fs::remove_file(&part);
        return Err(err);
    }

    let bytes = std::fs::read(&part)
        .with_context(|| format!("reading downloaded {}", part.display()))?;
    if let Err(err) = verify_nupkg(&bytes, &part) {
        let _ = std::fs::remove_file(&part);
        return Err(err);
    }
    let _ = std::fs::remove_file(&cached);
    let _ = std::fs::rename(&part, &cached);
    Ok(bytes)
}

fn verify_nupkg(bytes: &[u8], path: &Path) -> Result<()> {
    let actual = sha256_hex(bytes);
    if actual != NUPKG_SHA256 {
        bail!(
            "{} SHA-256 mismatch:\n  expected: {NUPKG_SHA256}\n  actual:   {actual}",
            path.display()
        );
    }
    Ok(())
}

fn download_file(url: &str, dest: &Path) -> Result<()> {
    let curl = if cfg!(windows) { "curl.exe" } else { "curl" };
    match Command::new(curl)
        .args(["-fsSL", "--retry", "3", "-o"])
        .arg(dest)
        .arg(url)
        .status()
    {
        Ok(status) if status.success() => Ok(()),
        Ok(status) if cfg!(windows) => {
            eprintln!("note: {curl} exited with {status}; retrying with PowerShell...");
            let _ = std::fs::remove_file(dest);
            download_with_powershell(url, dest)
        }
        Ok(status) => bail!("{curl} failed with status {status} while fetching {url}"),
        Err(err) if err.kind() == ErrorKind::NotFound && cfg!(windows) => {
            download_with_powershell(url, dest)
        }
        Err(err) => Err(err).with_context(|| format!("spawning {curl} to fetch {url}")),
    }
}

fn download_with_powershell(url: &str, dest: &Path) -> Result<()> {
    let script = "$ErrorActionPreference = 'Stop'; \
                  $ProgressPreference = 'SilentlyContinue'; \
                  [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12; \
                  Invoke-WebRequest -UseBasicParsing -Uri $env:AGILITY_URL -OutFile $env:AGILITY_OUT";
    let status = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .env("AGILITY_URL", url)
        .env("AGILITY_OUT", dest)
        .status()
        .context("spawning powershell.exe to download Agility SDK")?;
    if !status.success() {
        bail!("PowerShell download failed with status {status} while fetching {url}");
    }
    Ok(())
}

/// Extracts one file from a standard 32-bit ZIP archive (methods 0 and 8).
fn extract_zip_entry(zip: &[u8], wanted: &str) -> Result<Vec<u8>> {
    const EOCD_SIG: u32 = 0x0605_4b50;
    const CD_SIG: u32 = 0x0201_4b50;
    const LOCAL_SIG: u32 = 0x0403_4b50;

    if zip.len() < 22 {
        bail!("archive is too small to be a ZIP file");
    }
    let min_eocd = zip.len().saturating_sub(22 + u16::MAX as usize);
    let eocd_pos = (min_eocd..=zip.len() - 22)
        .rev()
        .find(|&pos| {
            read_u32_le(zip, pos) == Some(EOCD_SIG)
                && read_u16_le(zip, pos + 20)
                    .is_some_and(|comment| pos + 22 + usize::from(comment) == zip.len())
        })
        .ok_or_else(|| anyhow!("ZIP end-of-central-directory record not found"))?;

    let entry_count = usize::from(
        read_u16_le(zip, eocd_pos + 10).ok_or_else(|| anyhow!("truncated EOCD"))?,
    );
    let cd_size = read_u32_le(zip, eocd_pos + 12).ok_or_else(|| anyhow!("truncated EOCD"))? as usize;
    let cd_offset = read_u32_le(zip, eocd_pos + 16).ok_or_else(|| anyhow!("truncated EOCD"))? as usize;
    let cd_end = cd_offset
        .checked_add(cd_size)
        .filter(|&end| end <= zip.len())
        .ok_or_else(|| anyhow!("ZIP central directory out of bounds"))?;

    let mut pos = cd_offset;
    for _ in 0..entry_count {
        if pos + 46 > cd_end || read_u32_le(zip, pos) != Some(CD_SIG) {
            bail!("corrupt ZIP central directory entry at offset {pos}");
        }
        let method = read_u16_le(zip, pos + 10).unwrap();
        let comp_size = read_u32_le(zip, pos + 20).unwrap() as usize;
        let uncomp_size = read_u32_le(zip, pos + 24).unwrap() as usize;
        let name_len = usize::from(read_u16_le(zip, pos + 28).unwrap());
        let extra_len = usize::from(read_u16_le(zip, pos + 30).unwrap());
        let comment_len = usize::from(read_u16_le(zip, pos + 32).unwrap());
        let local_offset = read_u32_le(zip, pos + 42).unwrap() as usize;

        let name_end = pos
            .checked_add(46)
            .and_then(|p| p.checked_add(name_len))
            .filter(|&end| end <= cd_end)
            .ok_or_else(|| anyhow!("ZIP entry name out of bounds"))?;
        let name = String::from_utf8_lossy(&zip[pos + 46..name_end]).replace('\\', "/");
        pos = name_end
            .checked_add(extra_len)
            .and_then(|p| p.checked_add(comment_len))
            .filter(|&end| end <= cd_end)
            .ok_or_else(|| anyhow!("ZIP central directory entry truncated"))?;

        if !name.eq_ignore_ascii_case(wanted) {
            continue;
        }

        if local_offset + 30 > zip.len() || read_u32_le(zip, local_offset) != Some(LOCAL_SIG) {
            bail!("corrupt ZIP local header for {wanted}");
        }
        let local_name_len = usize::from(read_u16_le(zip, local_offset + 26).unwrap());
        let local_extra_len = usize::from(read_u16_le(zip, local_offset + 28).unwrap());
        let data_start = local_offset
            .checked_add(30)
            .and_then(|p| p.checked_add(local_name_len))
            .and_then(|p| p.checked_add(local_extra_len))
            .ok_or_else(|| anyhow!("ZIP local header overflow"))?;
        let data_end = data_start
            .checked_add(comp_size)
            .filter(|&end| end <= zip.len())
            .ok_or_else(|| anyhow!("ZIP entry payload out of bounds for {wanted}"))?;
        let payload = &zip[data_start..data_end];

        return match method {
            0 => {
                if payload.len() != uncomp_size {
                    bail!("stored ZIP entry {wanted} size mismatch");
                }
                Ok(payload.to_vec())
            }
            8 => inflate_raw(payload, uncomp_size)
                .ok_or_else(|| anyhow!("DEFLATE decompression failed for {wanted}")),
            other => bail!("unsupported ZIP compression method {other} for {wanted}"),
        };
    }

    bail!("entry `{wanted}` not found in archive")
}

fn inflate_raw(packed: &[u8], expected_len: usize) -> Option<Vec<u8>> {
    let mut state = zlib_rs::Inflate::new(false, 15);
    let mut out = vec![0u8; expected_len];
    let (mut in_pos, mut out_pos) = (0usize, 0usize);
    loop {
        if out_pos == expected_len {
            let mut extra = [0u8; 1];
            let status = state
                .decompress(&packed[in_pos..], &mut extra, zlib_rs::InflateFlush::NoFlush)
                .ok()?;
            return (status == zlib_rs::Status::StreamEnd
                && state.total_out() as usize == expected_len)
                .then_some(out);
        }
        let status = state
            .decompress(
                &packed[in_pos..],
                &mut out[out_pos..],
                zlib_rs::InflateFlush::NoFlush,
            )
            .ok()?;
        let next_in = state.total_in() as usize;
        let next_out = state.total_out() as usize;
        match status {
            zlib_rs::Status::StreamEnd => {
                return (next_out == expected_len).then_some(out);
            }
            zlib_rs::Status::Ok if next_in != in_pos || next_out != out_pos => {
                in_pos = next_in;
                out_pos = next_out;
            }
            zlib_rs::Status::Ok | zlib_rs::Status::BufError => return None,
        }
    }
}

fn read_u16_le(bytes: &[u8], at: usize) -> Option<u16> {
    let slice: [u8; 2] = bytes.get(at..at + 2)?.try_into().ok()?;
    Some(u16::from_le_bytes(slice))
}

fn read_u32_le(bytes: &[u8], at: usize) -> Option<u32> {
    let slice: [u8; 4] = bytes.get(at..at + 4)?.try_into().ok()?;
    Some(u32::from_le_bytes(slice))
}

/// FIPS 180-4 SHA-256, returned as 64 lowercase hex characters.
fn sha256_hex(data: &[u8]) -> String {
    let digest = sha256(data);
    let mut hex = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

fn sha256(data: &[u8]) -> [u8; 32] {
    #[rustfmt::skip]
    const K: [u32; 64] = [
        // rounds 0..15
        0x428a_2f98, 0x7137_4491, 0xb5c0_fbcf, 0xe9b5_dba5,
        0x3956_c25b, 0x59f1_11f1, 0x923f_82a4, 0xab1c_5ed5,
        0xd807_aa98, 0x1283_5b01, 0x2431_85be, 0x550c_7dc3,
        0x72be_5d74, 0x80de_b1fe, 0x9bdc_06a7, 0xc19b_f174,
        // rounds 16..31
        0xe49b_69c1, 0xefbe_4786, 0x0fc1_9dc6, 0x240c_a1cc,
        0x2de9_2c6f, 0x4a74_84aa, 0x5cb0_a9dc, 0x76f9_88da,
        0x983e_5152, 0xa831_c66d, 0xb003_27c8, 0xbf59_7fc7,
        0xc6e0_0bf3, 0xd5a7_9147, 0x06ca_6351, 0x1429_2967,
        // rounds 32..47
        0x27b7_0a85, 0x2e1b_2138, 0x4d2c_6dfc, 0x5338_0d13,
        0x650a_7354, 0x766a_0abb, 0x81c2_c92e, 0x9272_2c85,
        0xa2bf_e8a1, 0xa81a_664b, 0xc24b_8b70, 0xc76c_51a3,
        0xd192_e819, 0xd699_0624, 0xf40e_3585, 0x106a_a070,
        // rounds 48..63
        0x19a4_c116, 0x1e37_6c08, 0x2748_774c, 0x34b0_bcb5,
        0x391c_0cb3, 0x4ed8_aa4a, 0x5b9c_ca4f, 0x682e_6ff3,
        0x748f_82ee, 0x78a5_636f, 0x84c8_7814, 0x8cc7_0208,
        0x90be_fffa, 0xa450_6ceb, 0xbef9_a3f7, 0xc671_78f2,
    ];

    let mut h: [u32; 8] = [
        0x6a09_e667,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];

    let compress = |state: &mut [u32; 8], block: &[u8]| {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes(block[i * 4..i * 4 + 4].try_into().unwrap());
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = *state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (dst, add) in state.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *dst = dst.wrapping_add(add);
        }
    };

    let full_len = (data.len() / 64) * 64;
    for chunk in data[..full_len].chunks_exact(64) {
        compress(&mut h, chunk);
    }

    let rem = &data[full_len..];
    let mut tail = [0u8; 128];
    tail[..rem.len()].copy_from_slice(rem);
    tail[rem.len()] = 0x80;
    let padded_len = if rem.len() < 56 { 64 } else { 128 };
    let bit_len = (data.len() as u64).wrapping_mul(8);
    tail[padded_len - 8..padded_len].copy_from_slice(&bit_len.to_be_bytes());
    for chunk in tail[..padded_len].chunks_exact(64) {
        compress(&mut h, chunk);
    }

    let mut out = [0u8; 32];
    for (dst, word) in out.chunks_exact_mut(4).zip(h) {
        dst.copy_from_slice(&word.to_be_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_matches_fips_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn validates_profile_names() {
        assert!(validate_profile_name("release").is_ok());
        assert!(validate_profile_name("diag").is_ok());
        assert!(validate_profile_name("debug").is_ok());
        assert!(validate_profile_name("").is_err());
        assert!(validate_profile_name("..").is_err());
        assert!(validate_profile_name("../evil").is_err());
        assert!(validate_profile_name("a/b").is_err());
    }

    fn make_synthetic_zip(entries: &[(&str, u16, &[u8])]) -> Vec<u8> {
        let mut archive = Vec::new();
        let mut central = Vec::new();
        for &(name, method, raw) in entries {
            let payload = match method {
                0 => raw.to_vec(),
                8 => {
                    let mut buf = vec![0u8; zlib_rs::compress_bound(raw.len()) + 16];
                    let config = zlib_rs::DeflateConfig {
                        window_bits: -15,
                        ..zlib_rs::DeflateConfig::new(6)
                    };
                    let (packed, rc) = zlib_rs::compress_slice(&mut buf, raw, config);
                    assert_eq!(rc, zlib_rs::ReturnCode::Ok);
                    packed.to_vec()
                }
                _ => unreachable!(),
            };
            let local_offset = archive.len() as u32;
            let name_bytes = name.as_bytes();
            // Local file header
            archive.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
            archive.extend_from_slice(&20u16.to_le_bytes());
            archive.extend_from_slice(&0u16.to_le_bytes());
            archive.extend_from_slice(&method.to_le_bytes());
            archive.extend_from_slice(&0u32.to_le_bytes());
            archive.extend_from_slice(&0u32.to_le_bytes());
            archive.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            archive.extend_from_slice(&(raw.len() as u32).to_le_bytes());
            archive.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            archive.extend_from_slice(&0u16.to_le_bytes());
            archive.extend_from_slice(name_bytes);
            archive.extend_from_slice(&payload);

            // Central directory entry
            central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&method.to_le_bytes());
            central.extend_from_slice(&0u32.to_le_bytes());
            central.extend_from_slice(&0u32.to_le_bytes());
            central.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            central.extend_from_slice(&(raw.len() as u32).to_le_bytes());
            central.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u32.to_le_bytes());
            central.extend_from_slice(&local_offset.to_le_bytes());
            central.extend_from_slice(name_bytes);
        }
        let cd_offset = archive.len() as u32;
        let cd_size = central.len() as u32;
        archive.extend_from_slice(&central);
        // End of central directory
        archive.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        archive.extend_from_slice(&0u16.to_le_bytes());
        archive.extend_from_slice(&0u16.to_le_bytes());
        archive.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        archive.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        archive.extend_from_slice(&cd_size.to_le_bytes());
        archive.extend_from_slice(&cd_offset.to_le_bytes());
        archive.extend_from_slice(&0u16.to_le_bytes());
        archive
    }

    #[test]
    fn extracts_stored_and_deflated_zip_entries() {
        let stored = b"stored payload";
        let deflated = b"repeated repeated repeated repeated payload for deflate test!";
        let zip = make_synthetic_zip(&[
            ("build/native/bin/x64/D3D12Core.dll", 8, deflated),
            ("build/native/bin/x64/d3d12SDKLayers.dll", 0, stored),
        ]);
        assert_eq!(
            extract_zip_entry(&zip, "build/native/bin/x64/D3D12Core.dll").unwrap(),
            deflated
        );
        assert_eq!(
            extract_zip_entry(&zip, "build/native/bin/x64/d3d12SDKLayers.dll").unwrap(),
            stored
        );
        assert!(extract_zip_entry(&zip, "missing.dll").is_err());
    }
}
