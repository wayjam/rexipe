use rexipe::commands::{cmd_remove, cmd_sync, load_user_config, RuntimePaths};
use rexipe::config_edit::{add_plugin_declaration, remove_plugin_from_toml, PluginDeclaration};
use rexipe::model::ir::AdapterKind;
use rexipe::model::source::VersionTarget;
use rexipe::error::RexipeError;
use rexipe::model::config::UserConfig;
use rexipe::model::source::{PluginId, PluginSource, SourceError, VersionSpec};
use std::fs;
use tempfile::TempDir;

#[test]
fn plugin_id_and_source_boundary_validation() {
    assert!(PluginId::new("smart-splits_2.0").is_ok());
    assert!(matches!(
        PluginId::new(""),
        Err(SourceError::InvalidPluginId(_))
    ));
    assert!(matches!(
        PluginId::new("BadUpper"),
        Err(SourceError::InvalidPluginId(_))
    ));
    assert!(matches!(
        PluginId::new("-leading-dash"),
        Err(SourceError::InvalidPluginId(_))
    ));

    let gh: PluginSource = "github:alice/rex-pack@panes/picker".parse().unwrap();
    assert_eq!(
        gh,
        PluginSource::GitHub {
            owner: "alice".to_string(),
            repo: "rex-pack".to_string(),
            subdir: Some("panes/picker".to_string()),
        }
    );

    assert!(matches!(
        "github:alice/rex-pack@../escape".parse::<PluginSource>(),
        Err(SourceError::InvalidSubdir(_))
    ));
    assert!(matches!(
        "ftp:example.com/repo".parse::<PluginSource>(),
        Err(SourceError::InvalidSourceFormat(_))
    ));
    assert!(matches!(
        "github:only-owner".parse::<PluginSource>(),
        Err(SourceError::InvalidSourceFormat(_))
    ));
}

#[test]
fn toml_edit_preserves_comments_on_add_and_remove() {
    let initial = "# Top comment\nschema = 1\n\n# Plugins section\n[plugins]\n";
    let id = PluginId::new("demo").unwrap();
    let src: PluginSource = "github:alice/demo".parse().unwrap();
    let ver = VersionSpec::parse("^1.0").unwrap();

    let added = add_plugin_declaration(
        initial,
        &id,
        &src,
        &VersionTarget::Version(ver),
        Some("npm ci"),
        &PluginDeclaration {
            adapter: Some(AdapterKind::LuaFile),
            recipe: None,
            main: None,
            entry: Some("init.lua".into()),
            init: None,
        },
    )
    .unwrap();
    assert!(added.contains("# Top comment"));
    assert!(added.contains("# Plugins section"));
    let parsed = UserConfig::parse_toml(&added).unwrap();
    let demo = parsed.plugins.get(&id).unwrap();
    assert_eq!(demo.build.as_ref().unwrap().normalized_steps(), ["npm ci"]);

    let removed = remove_plugin_from_toml(&added, &id).unwrap();
    assert!(removed.contains("# Top comment"));
    assert!(!UserConfig::parse_toml(&removed)
        .unwrap()
        .plugins
        .contains_key(&id));
}

#[test]
fn include_fragments_merge_deterministically_and_reject_duplicates() {
    let work = TempDir::new().unwrap();
    let dir = work.path().join("plugins.d");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("10-alpha.toml"),
        "[plugins.alpha]\nsource = \"github:alice/alpha\"\nadapter = \"lua-file\"\nentry = \"init.lua\"\n",
    )
    .unwrap();
    fs::write(
        dir.join("20-beta.toml"),
        "[plugins.beta]\nsource = \"github:alice/beta\"\nadapter = \"lua-file\"\nentry = \"init.lua\"\n",
    )
    .unwrap();

    let cfg_path = work.path().join("plugins.toml");
    fs::write(&cfg_path, "schema = 1\ninclude = [\"plugins.d/*.toml\"]\n").unwrap();
    let cfg = load_user_config(&cfg_path).unwrap();
    let keys: Vec<&str> = cfg.plugins.keys().map(PluginId::as_str).collect();
    assert_eq!(keys, vec!["alpha", "beta"]);

    // Duplicate ID across fragment and main config must fail.
    fs::write(
        &cfg_path,
        "schema = 1\ninclude = [\"plugins.d/*.toml\"]\n[plugins.alpha]\nsource = \"github:bob/alpha\"\nadapter = \"lua-file\"\nentry = \"init.lua\"\n",
    )
    .unwrap();
    assert!(matches!(
        load_user_config(&cfg_path),
        Err(RexipeError::Config(msg)) if msg.contains("duplicate plugin 'alpha'")
    ));
}

#[test]
fn remove_edits_included_fragment_file_and_rejects_readonly() {
    let work = TempDir::new().unwrap();
    let plugins_d = work.path().join("plugins.d");
    fs::create_dir_all(&plugins_d).unwrap();
    let frag_path = plugins_d.join("20-beta.toml");
    let beta_dir = work.path().join("beta");
    fs::create_dir_all(&beta_dir).unwrap();
    fs::write(beta_dir.join("init.lua"), "return {}\n").unwrap();

    fs::write(
        &frag_path,
        format!(
            "# keep comment\nschema = 1\n\n[plugins.beta]\nsource = \"path:{}\"\nadapter = \"lua-file\"\nentry = \"init.lua\"\n",
            beta_dir.display()
        ),
    )
    .unwrap();
    let cfg_path = work.path().join("plugins.toml");
    fs::write(&cfg_path, "schema = 1\ninclude = [\"plugins.d/*.toml\"]\n").unwrap();
    let paths = RuntimePaths {
        config_path: cfg_path.clone(),
        lockfile_path: work.path().join("plugins.lock"),
        data_dir: work.path().join("data"),
    };

    cmd_sync(&paths, false, true).unwrap();
    cmd_remove(&paths, "beta", true).unwrap();
    let updated_frag = fs::read_to_string(&frag_path).unwrap();
    assert!(updated_frag.contains("# keep comment"));
    assert!(!updated_frag.contains("[plugins.beta]"));

    #[cfg(unix)]
    {
        let store_frag = work.path().join("store-frag.toml");
        fs::write(
            &store_frag,
            format!(
                "[plugins.gamma]\nsource = \"path:{}\"\nadapter = \"lua-file\"\nentry = \"init.lua\"\n",
                beta_dir.display()
            ),
        )
        .unwrap();
        let link_frag = plugins_d.join("30-gamma.toml");
        std::os::unix::fs::symlink(&store_frag, &link_frag).unwrap();
        assert!(matches!(
            cmd_remove(&paths, "gamma", true),
            Err(RexipeError::Config(msg)) if msg.contains("read-only or a symlink")
        ));
    }
}
