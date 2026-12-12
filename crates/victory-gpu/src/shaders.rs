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
    /// Compiles `source` at run time with the exact `D3DCompile` flags used by `build.rs` and
    /// `crate::host::compile`, so this test verifies byte-for-byte identity even before or after
    /// `host::compile` delegates to [`super::find`].
    fn compile_runtime(source: &str, entry: &str, target: &str) -> Vec<u8> {
        use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
        use windows::Win32::Graphics::Direct3D::ID3DBlob;
        let entry_c = std::ffi::CString::new(entry).unwrap();
        let target_c = std::ffi::CString::new(target).unwrap();
        let mut code: Option<ID3DBlob> = None;
        let mut errors: Option<ID3DBlob> = None;
        // SAFETY: source and CString names live through the call; out pointers are ours.
        let compiled = unsafe {
            D3DCompile(
                source.as_ptr().cast(),
                source.len(),
                windows::core::s!("victory"),
                None,
                None,
                windows::core::PCSTR(entry_c.as_ptr().cast()),
                windows::core::PCSTR(target_c.as_ptr().cast()),
                0,
                0,
                &mut code,
                Some(&mut errors),
            )
        };
        if let Err(e) = compiled {
            let msg = errors
                .map(|b| {
                    // SAFETY: blob's own buffer.
                    let bytes = unsafe {
                        std::slice::from_raw_parts(b.GetBufferPointer().cast::<u8>(), b.GetBufferSize())
                    };
                    String::from_utf8_lossy(bytes).into_owned()
                })
                .unwrap_or_default();
            panic!("{entry} ({target}) failed at run time: {e}: {msg}");
        }
        let code = code.expect("compiled shader blob");
        // SAFETY: blob's own buffer.
        unsafe {
            std::slice::from_raw_parts(code.GetBufferPointer().cast::<u8>(), code.GetBufferSize())
                .to_vec()
        }
    }

    /// Every form the run compiles was compiled when the crate was built, and its bytes are those
    /// the run-time compiler gives now: the same compiler, so the same programs.
    #[test]
    fn every_form_is_precompiled_and_the_same_as_at_run_time() {
        let forms = crate::shader_sources::forms();
        assert_eq!(super::PRECOMPILED.len(), forms.len(), "one compiled form per form");
        for (source, entry, target) in forms {
            let built = super::find(&source, entry, target)
                .unwrap_or_else(|| panic!("{entry} ({target}) not precompiled"));
            let now = compile_runtime(&source, entry, target);
            assert_eq!(built, &now[..], "{entry} ({target}): the same bytes");
        }
    }

    /// Key `SOURCE` constants in modules stay byte-for-byte synchronized with `shader_sources`.
    #[test]
    fn module_sources_match_shader_sources() {
        assert_eq!(crate::ambient::SOURCE, crate::shader_sources::AMBIENT);
        assert_eq!(crate::streamline::stretch::SOURCE, crate::shader_sources::STRETCH);
        assert_eq!(crate::host::CARD_COMPARE, crate::shader_sources::CARD_COMPARE);
        assert_eq!(
            crate::host::CARD_COMPARE_BATCH,
            crate::shader_sources::CARD_COMPARE_BATCH
        );
        assert_eq!(crate::rt::DECODE, crate::shader_sources::RT_DECODE);
        assert_eq!(crate::rt::POSITIONS, crate::shader_sources::RT_POSITIONS);
        assert_eq!(crate::rt::INSTANCES, crate::shader_sources::RT_INSTANCES);
    }
}
