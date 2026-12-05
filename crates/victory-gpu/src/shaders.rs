//! Our own HLSL programs compiled when the crate was built (build.rs, [`crate::shader_sources`]),
//! found by their whole source, entry and target. The run then needs no shader compiler of the
//! system (issue #407: under Wine the run-time one refused them; diagnosis by kwaadrat, #388,
//! #409, #411). `VICTORY_SHADERS_AT_RUNTIME=1` compiles them at run time as before.

// `PRECOMPILED: &[([u8; 32], &[u8])]`, written by build.rs (empty where it could not compile).
include!(concat!(env!("OUT_DIR"), "/precompiled.rs"));

/// The bytes compiled ahead of time for this form, if any.
pub(crate) fn find(source: &str, entry: &str, target: &str) -> Option<&'static [u8]> {
    static AT_RUNTIME: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *AT_RUNTIME.get_or_init(|| std::env::var_os("VICTORY_SHADERS_AT_RUNTIME").is_some_and(|v| v == "1")) {
        return None;
    }
    let key = crate::shader_sources::form_key(source, entry, target);
    PRECOMPILED.iter().find(|(k, _)| *k == key).map(|(_, bytes)| *bytes)
}

#[cfg(test)]
mod tests {
    /// Every form the run compiles was compiled when the crate was built, and its bytes are those
    /// the run-time compiler gives now: the same compiler, so the same programs.
    #[test]
    fn every_form_is_precompiled_and_the_same_as_at_run_time() {
        let forms = crate::shader_sources::forms();
        assert_eq!(super::PRECOMPILED.len(), forms.len(), "one compiled form per form");
        for (source, entry, target) in forms {
            let built = super::find(&source, entry, target).unwrap_or_else(|| panic!("{entry} ({target}) not precompiled"));
            let entry_c = std::ffi::CString::new(entry).unwrap();
            let target_c = std::ffi::CString::new(target).unwrap();
            let now = crate::host::compile_now(
                &source,
                windows::core::PCSTR(entry_c.as_ptr().cast()),
                windows::core::PCSTR(target_c.as_ptr().cast()),
            )
            .expect("compiles at run time");
            assert_eq!(built, &now[..], "{entry} ({target}): the same bytes");
        }
    }
}
