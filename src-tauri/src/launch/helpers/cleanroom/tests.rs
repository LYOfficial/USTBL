use super::*;
use crate::instance::helpers::client_json::{ComponentLaunchProfile, DownloadsValue};
use crate::instance::helpers::loader::cleanroom::FOUNDATION;
use crate::launch::helpers::file_validator::{
  get_native_library_artifacts, get_nonnative_library_artifacts, get_nonnative_library_paths,
};
use crate::storage::test_support::TempDir;
use serde_json::json;
use std::io::Write;
use zip::write::SimpleFileOptions;

fn zip(path: &Path, entries: &[(&str, &str)]) {
  fs::create_dir_all(path.parent().unwrap()).unwrap();
  let mut zip = zip::ZipWriter::new(File::create(path).unwrap());
  for (name, data) in entries {
    zip.start_file(*name, SimpleFileOptions::default()).unwrap();
    zip.write_all(data.as_bytes()).unwrap();
  }
  zip.finish().unwrap();
}

fn configure(root: &Path, path: &str) {
  fs::create_dir_all(root.join("config")).unwrap();
  fs::write(
    root.join(CONFIG),
    format!("general {{\n B:\"Use Local MMC Pack\"=true\n S:\"Local MMC Pack Path\"={path}\n}}\n"),
  )
  .unwrap();
}

fn relauncher(path: &Path) {
  zip(
    path,
    &[
      ("com/cleanroommc/relauncher/Relauncher.class", "stub"),
      (
        "META-INF/MANIFEST.MF",
        "FMLCorePlugin: com.cleanroommc.relauncher.Relauncher\r\n",
      ),
    ],
  );
}

fn forge(root: &Path) -> (Instance, McClientInfo) {
  let mut instance = Instance {
    version_path: root.into(),
    version: "1.12.2".into(),
    ..Default::default()
  };
  instance.mod_loader.loader_type = ModLoaderType::Forge;
  let mut client = McClientInfo {
    id: "user-instance".into(),
    main_class: Some("net.minecraft.launchwrapper.Launch".into()),
    ..Default::default()
  };
  client.downloads.insert(
    "client".into(),
    DownloadsValue {
      sha1: "ab".repeat(20),
      ..Default::default()
    },
  );
  client.asset_index.id = "installed-assets".into();
  (instance, client)
}

fn embedded(root: &Path, versions: &[i32], main: &str) {
  let game = json!({
    "uid":"net.minecraft", "version":"1.12.2", "mainClass":main,
    "compatibleJavaMajors": versions, "assetIndex":{"id":"1.12","url":"https://example.invalid/index"},
    "mainJar":{"name":"test:mc:1", "downloads":{"artifact":{"sha1":"ab".repeat(20)}}},
    "libraries":[{"name":"com.cleanroommc:cleanroom:0.6.13-alpha"}, {"name":"top.outlands:foundation:1"},
      {"name":"test:voice:1"}, {"name":"test:voice:1", "natives":{"windows":"native", "osx":"native", "linux":"native"}}]
  });
  zip(
    &root.join("packs/client.zip"),
    &[
      (
        "mmc-pack.json",
        r#"{"formatVersion":1,"components":[{"uid":"net.minecraft","version":"1.12.2"}]}"#,
      ),
      ("instance.cfg", "OverrideJavaArgs=true\nJvmArgs=-Xmx99G"),
      ("patches/net.minecraft.json", &game.to_string()),
    ],
  );
}

#[tokio::test]
async fn embedded_chain_is_ephemeral_and_keeps_both_voice_artifacts() {
  let dir = TempDir::new("cleanroom");
  let root = &dir.0;
  let (instance, mut client) = forge(root);
  relauncher(&root.join("mods/renamed.jar"));
  configure(root, "packs\\client.zip");
  embedded(root, &[25, 26], FOUNDATION);
  assert_eq!(
    prepare(&instance, root, &mut client, true).await.unwrap(),
    Runtime::Bootstrap
  );
  assert!(runtime_version(&client).is_none());
  assert_eq!(
    prepare(&instance, root, &mut client, false).await.unwrap(),
    Runtime::Direct
  );
  assert_eq!(runtime_version(&client), Some("0.6.13-alpha"));
  assert_eq!(client.asset_index.id, "installed-assets");
  assert_eq!(client.id, "user-instance");
  assert_eq!(
    client
      .component_profile
      .as_ref()
      .unwrap()
      .compatible_java_majors,
    [25, 26]
  );
  assert_eq!(get_nonnative_library_artifacts(&client).len(), 3);
  assert_eq!(get_native_library_artifacts(&client).len(), 1);
  assert!(!serde_json::to_string(&client).unwrap().contains("99G"));
  assert_eq!(fs::read_dir(root).unwrap().count(), 3);
  assert_eq!(
    prepare(&instance, root, &mut client, true).await.unwrap(),
    Runtime::Direct
  );
}

#[tokio::test]
async fn installed_cleanroom_recovers_the_platform_jar_before_validation_and_launch() {
  let older = json!({
    "name":"com.mojang:text2speech:1.10.3",
    "rules":[{"action":"allow"},{"action":"disallow","os":{"name":"osx-arm64"}}],
    "downloads":{"artifact":{"path":"speech/old.jar"}}
  });
  let newer = json!({
    "name":"com.mojang:text2speech:1.11.3",
    "rules":[{"action":"allow","os":{"name":"osx-arm64"}}],
    "downloads":{"artifact":{"path":"speech/new.jar"}}
  });
  let mut client: McClientInfo = serde_json::from_value(json!({
    "mainClass":FOUNDATION,
    "libraries":[{"name":"com.cleanroommc:cleanroom:0.6.13-alpha"},
      {"name":"top.outlands:foundation:0.19.11"},newer],
    "patches":[{"id":"cleanroom","libraries":[older,newer]}]
  }))
  .unwrap();
  let instance = Instance {
    version: "1.12.2".into(),
    ..Default::default()
  };
  let root = Path::new("libraries");
  let expected = if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
    "speech/new.jar"
  } else {
    "speech/old.jar"
  };
  for _ in 0..2 {
    assert_eq!(
      prepare(&instance, root, &mut client, false).await.unwrap(),
      Runtime::Direct
    );
    let checked = get_nonnative_library_artifacts(&client);
    assert_eq!(checked.len(), 1);
    assert_eq!(checked[0].path, expected);
    let paths = get_nonnative_library_paths(&client, root).unwrap();
    assert_eq!(paths.len(), 3);
    assert!(paths.contains(&root.join(expected)));
  }
}

#[tokio::test]
async fn stale_config_disabled_jar_or_unrelated_client_does_not_override_launch() {
  let dir = TempDir::new("cleanroom-disabled");
  let root = &dir.0;
  let (mut instance, mut client) = forge(root);
  configure(root, "absent.zip");
  relauncher(&root.join("mods/relauncher.jar.disabled"));
  zip(
    &root.join("mods/relauncher.jar"),
    &[("META-INF/MANIFEST.MF", "unrelated")],
  );
  assert_eq!(
    prepare(&instance, root, &mut client, false).await.unwrap(),
    Runtime::Standard
  );
  relauncher(&root.join("mods/1.12.2/relauncher.jar"));
  instance.mod_loader.loader_type = ModLoaderType::Fabric;
  assert_eq!(
    prepare(&instance, root, &mut client, false).await.unwrap(),
    Runtime::Standard
  );
  instance.mod_loader.loader_type = ModLoaderType::Forge;
  client.component_profile = Some(ComponentLaunchProfile::default());
  assert_eq!(
    prepare(&instance, root, &mut client, false).await.unwrap(),
    Runtime::Standard
  );
  assert_eq!(
    local_pack(
      "general {\n B:\"Use Local MMC Pack\"=false\n S:\"Local MMC Pack Path\"=pack.zip\n}"
    ),
    None
  );
}

#[tokio::test]
async fn invalid_local_chains_do_not_replace_forge() {
  let dir = TempDir::new("cleanroom-invalid");
  let root = &dir.0;
  let (instance, mut client) = forge(root);
  relauncher(&root.join("mods/relauncher.jar"));
  assert_eq!(
    prepare(&instance, root, &mut client, false).await.unwrap(),
    Runtime::Bootstrap
  );
  for path in ["../outside.zip", "C:\\other.zip", "", "absent.zip"] {
    configure(root, path);
    assert_eq!(
      prepare(&instance, root, &mut client, false)
        .await
        .unwrap_err()
        .0,
      "INVALID_CLEANROOM_PACK"
    );
  }
  configure(root, "packs/client.zip");
  for (java, main) in [(8, FOUNDATION), (21, FOUNDATION), (25, "other.Main")] {
    embedded(root, &[java], main);
    assert!(prepare(&instance, root, &mut client, false).await.is_err());
  }
  embedded(root, &[25], FOUNDATION);
  client.downloads.get_mut("client").unwrap().sha1 = "cd".repeat(20);
  assert!(prepare(&instance, root, &mut client, false).await.is_err());
  assert!(client.component_profile.is_none());
  assert_eq!(
    client.main_class.as_deref(),
    Some("net.minecraft.launchwrapper.Launch")
  );
}

#[test]
fn older_installer_profiles_use_the_loader_floor_without_downgrading_the_client() {
  for (version, java, expected) in [
    ("0.4.4-alpha", 8, 21),
    ("0.5.0-alpha", 8, 25),
    ("0.6.13-alpha", 26, 26),
    ("unknown", 8, 25),
  ] {
    let mut client:McClientInfo=serde_json::from_value(json!({
      "mainClass":FOUNDATION, "javaVersion":{"majorVersion":java},
      "libraries":[{"name":format!("com.cleanroommc:cleanroom:{version}")}, {"name":"top.outlands:foundation:1"},
        {"name":"org.lwjgl.lwjgl:lwjgl:2.9.4"}, {"name":"net.java.dev.jna:platform:3.4.0"},
        {"name":"com.ibm.icu:icu4j-core-mojang:51.2"},{"name":"org.lwjgl:lwjgl:3.4.1"}]
    })).unwrap();
    assert_eq!(prepare_direct(&mut client).unwrap(), Runtime::Direct);
    assert_eq!(client.java_version.unwrap().major_version, expected);
    assert_eq!(client.libraries.len(), 3);
    assert_eq!(client.libraries[2].name, "org.lwjgl:lwjgl:3.4.1");
  }
}
