//! Applying a title profile's patch groups (`docs/title-profile-format.md`)
//! to the executable's image: before it is mapped (the prepared copy, by
//! image offset through the section table), or once mapped (the image in
//! memory, before any of its code runs). All or nothing, over every group a
//! choice needs: every site's stock bytes of all of them are checked and
//! their bytes worked out first ([`plan_prepared`]), and nothing is written
//! if one differs, or one asks for a value the run has not given.

use victory_profile::{Profile, Refused, Values};

use crate::PreparedImage;

/// The bytes of the prepared image `image` at image offset `offset`, `len`
/// of them, as a range of its file.
fn file_range(image: &PreparedImage, offset: u64, len: usize) -> Option<std::ops::Range<usize>> {
    let file = image.info.rva_to_file_offset(u32::try_from(offset).ok()?)? as usize;
    let end = file.checked_add(len)?;
    (end <= image.bytes.len()).then_some(file..end)
}

/// The runs (image offset, bytes) that `groups` (each with its values) would
/// write into `image`, every group checked; nothing is written.
pub fn plan_prepared(profile: &Profile, groups: &[(&str, &Values)], image: &PreparedImage) -> Result<Vec<(u64, Vec<u8>)>, Refused> {
    let mut runs = Vec::new();
    for &(group, values) in groups {
        let mut more = profile.writes(group, values, |offset, len| file_range(image, offset, len).map(|r| image.bytes[r].to_vec()))?;
        // Every run lies within a site checked above, so inside the image.
        if let Some(&(offset, _)) = more.iter().find(|(offset, bytes)| file_range(image, *offset, bytes.len()).is_none()) {
            return Err(Refused::Stock { group: group.to_string(), offset });
        }
        runs.append(&mut more);
    }
    Ok(runs)
}

/// Writes `runs` of [`plan_prepared`] into `image`; the bytes written.
pub fn write_prepared(runs: &[(u64, Vec<u8>)], image: &mut PreparedImage) -> usize {
    let mut written = 0;
    for (offset, bytes) in runs {
        if let Some(r) = file_range(image, *offset, bytes.len()) {
            image.bytes[r].copy_from_slice(bytes);
            written += bytes.len();
        }
    }
    written
}

/// Applies `groups` to the prepared image `image`, all or nothing; the bytes
/// written.
pub fn apply_prepared(profile: &Profile, groups: &[(&str, &Values)], image: &mut PreparedImage) -> Result<usize, Refused> {
    let runs = plan_prepared(profile, groups, image)?;
    let written = write_prepared(&runs, image);
    let names: Vec<&str> = groups.iter().map(|g| g.0).collect();
    tracing::info!(groups = ?names, written, "title profile: patch groups applied");
    Ok(written)
}

/// Applies `group` to the image of `size` bytes mapped at `base`, all or
/// nothing: every site is checked, then every run made writable, and only
/// then is anything written (a run Windows would not make writable leaves
/// the group unwritten). The bytes written.
///
/// # Safety
/// The image stays mapped and no thread runs its code yet.
#[cfg(windows)]
pub unsafe fn apply_mapped(profile: &Profile, group: &str, values: &Values, base: usize, size: usize) -> Result<usize, Refused> {
    use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
    use windows_sys::Win32::System::Memory::{PAGE_EXECUTE_READWRITE, VirtualProtect};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let inside = |offset: u64, len: usize| usize::try_from(offset).ok().and_then(|o| o.checked_add(len)).is_some_and(|end| end <= size);
    let runs = profile.writes(group, values, |offset, len| {
        // SAFETY: inside the mapped image (checked).
        inside(offset, len).then(|| unsafe { std::slice::from_raw_parts((base + offset as usize) as *const u8, len) }.to_vec())
    })?;
    // Every run made writable first; each one's old protection kept.
    let mut opened: Vec<(usize, usize, u32)> = Vec::with_capacity(runs.len());
    for (offset, bytes) in &runs {
        let at = base + *offset as usize;
        let mut old = 0;
        // SAFETY: bytes of a site checked above; nothing runs them yet.
        if unsafe { VirtualProtect(at as *const _, bytes.len(), PAGE_EXECUTE_READWRITE, &mut old) } == 0 {
            for &(at, len, old) in &opened {
                let mut was = 0;
                // SAFETY: put back as it was.
                unsafe { VirtualProtect(at as *const _, len, old, &mut was) };
            }
            tracing::warn!(group, offset = %format_args!("{offset:#x}"), "title profile: Windows would not make a patch site writable; the group is not applied");
            return Err(Refused::Stock { group: group.to_string(), offset: *offset });
        }
        opened.push((at, bytes.len(), old));
    }
    let mut written = 0;
    for ((_, bytes), &(at, len, old)) in runs.iter().zip(&opened) {
        // SAFETY: made writable above; put back after.
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), at as *mut u8, len);
            let mut was = 0;
            VirtualProtect(at as *const _, len, old, &mut was);
            FlushInstructionCache(GetCurrentProcess(), at as *const _, len);
        }
        written += len;
    }
    tracing::info!(group, written, "title profile: patch group applied");
    Ok(written)
}
