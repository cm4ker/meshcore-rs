use meshcore::companion::*;
use meshcore::identity::LocalIdentity;
use meshcore::mesh::MeshCtx;
use meshcore::radio::RadioParams;

#[test]
fn buzzer_custom_variable_survives_saved_preferences() {
    let mut node = Companion::new(CompanionPrefs::default(), Board { has_buzzer: true, ..Default::default() });
    let mut ctx = MeshCtx::new(LocalIdentity::from_seed(&[1; 32]), [1; 16], RadioParams::default(), 1_760_000_000);
    for (value, quiet) in [(b'1', false), (b'0', true)] {
        let mut frame = vec![CMD_SET_CUSTOM_VAR];
        frame.extend_from_slice(b"buzzer:");
        frame.push(value);
        node.handle_frame(&mut ctx, &frame);
        assert_eq!(node.take_frame(), Some(vec![RESP_CODE_OK]));
        assert_eq!(node.prefs.buzzer_quiet, quiet);
        assert!(node.take_effects().save_prefs);
        node.prefs = CompanionPrefs::deserialize(&node.prefs.serialize(), 22);
        assert_eq!(node.prefs.buzzer_quiet, quiet);
    }
}

#[test]
fn older_preferences_keep_the_silent_default() {
    assert!(CompanionPrefs::deserialize("name=old node\n", 22).buzzer_quiet);
}
