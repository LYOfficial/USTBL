use super::*;
use crate::instance::modpack::components::files::StagedFiles;
use std::io::Write;
use std::path::PathBuf;
use zip::write::SimpleFileOptions;

struct Temp(PathBuf);
impl Temp {
  fn new() -> Self {
    let path = std::env::temp_dir().join(format!("ustbl-multimc-test-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&path).unwrap();
    Self(path)
  }
}
impl Drop for Temp {
  fn drop(&mut self) {
    let _ = fs::remove_dir_all(&self.0);
  }
}

fn patch(uid: &str, requires: &[&str]) -> Patch {
  serde_json::from_value(serde_json::json!({"uid":uid,"version":"1", "requires":requires.iter().map(|uid|serde_json::json!({"uid":uid,"equals":"1"})).collect::<Vec<_>>() })).unwrap()
}

#[test]
fn dependencies_are_ordered_and_cycles_conflicts_and_versions_fail() {
  let game = patch("net.minecraft", &["org.lwjgl3"]);
  let graphics = patch("org.lwjgl3", &[]);
  let result = order_patches(vec![game.clone(), graphics.clone()]).unwrap();
  assert_eq!(result[0].uid, "org.lwjgl3");
  assert!(order_patches(vec![game.clone()]).is_err());
  assert!(order_patches(vec![game.clone(), patch("org.lwjgl3", &["net.minecraft"])]).is_err());
  let mut other_version = graphics.clone();
  other_version.version = "2".into();
  assert!(order_patches(vec![game.clone(), other_version]).is_err());
  let mut conflict = graphics;
  conflict.conflicts.push(Requirement {
    uid: "net.minecraft".into(),
    equals: None,
    suggests: None,
  });
  assert!(order_patches(vec![game, conflict]).is_err());
}

#[test]
fn rejects_unsafe_paths_and_unsupported_launch_features() {
  for value in [
    "../escape",
    "/absolute",
    "C:/absolute",
    "a\\b",
    "dir/../x",
    "jar:stream",
    "dir./file",
    "./x",
    "a//b",
    "CON.jar",
    "dir/lpt1",
  ] {
    assert!(safe_relative(value).is_err(), "{value}");
  }
  assert!(safe_relative("com/example/library/1.0/library-1.0.jar").is_ok());
  let mut p = patch("custom", &[]);
  p.other.insert(
    "jarMods".into(),
    serde_json::json!([{"name":"unknown:mod:1"}]),
  );
  assert!(p.validate().is_err());
  p.other.clear();
  p.traits.push("unknownLaunchMode".into());
  assert!(p.validate().is_err());
}

fn archive(temp: &Temp, game_dir: &str) -> File {
  let path = temp.0.join("pack.zip");
  let mut zip = zip::ZipWriter::new(File::create(&path).unwrap());
  // Synthetic metadata only. No Minecraft, GTNH or third-party jar is distributed.
  let entries = vec![
    ("pack/mmc-pack.json".into(), serde_json::json!({"formatVersion":1,"components":[{"uid":"net.minecraft","version":"1.7.10"},{"uid":"example.bootstrap","version":"1"}]}).to_string()),
    ("pack/instance.cfg".into(), "name=Synthetic Pack\nOverrideJavaArgs=false".into()),
    ("pack/patches/net.minecraft.json".into(), serde_json::json!({"uid":"net.minecraft","version":"1.7.10","compatibleJavaMajors":[17,21],"compatibleJavaName":"java-runtime-test","mainClass":"original.Main","mainJar":{"name":"test:client:1","MMC-hint":"local"},"assetIndex":{"id":"test","url":"https://example.invalid/assets.json"},"minecraftArguments":"--username ${auth_player_name}","libraries":[{"name":"test:dependency:1.0","url":"https://example.invalid/maven/"}]}).to_string()),
    ("pack/patches/example.bootstrap.json".into(), serde_json::json!({"uid":"example.bootstrap","version":"1","mainClass":"example.bootstrap.Main","+jvmArgs":["-Dexample=value"],"requires":[{"uid":"net.minecraft","equals":"1.7.10"}],"libraries":[{"name":"test:bootstrap:1","MMC-hint":"local"},{"name":"test:dependency:2.0","url":"https://example.invalid/maven/"}],"mavenFiles":[{"name":"test:installer:1:installer","url":"https://example.invalid/"}]}).to_string()),
    ("pack/libraries/bootstrap-1.jar".into(), "synthetic early classpath".into()),
    ("pack/libraries/client-1.jar".into(), "synthetic client".into()),
    (format!("pack/{game_dir}/config/example.cfg"), "example=true".into()),
  ];
  for (name, text) in entries {
    zip.start_file(name, SimpleFileOptions::default()).unwrap();
    zip.write_all(text.as_bytes()).unwrap();
  }
  zip.finish().unwrap();
  File::open(path).unwrap()
}

#[tokio::test]
async fn local_components_resolve_offline_and_round_trip_with_ordered_classpath() {
  for game_dir in [".minecraft", "minecraft"] {
    let temp = Temp::new();
    let file = archive(&temp, game_dir);
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let mut resolved = ResolvedProfile::from_archive(&client, &file)
      .await
      .unwrap()
      .unwrap();
    resolved.client.id = "imported".into();
    let libraries = temp.0.join("libraries");
    let instance = temp.0.join("imported");
    resolved.materialize(&file, &libraries, &instance).unwrap();
    crate::instance::modpack::formats::manifest::extract_overrides(&file, &instance).unwrap();
    assert_eq!(
      fs::read_to_string(instance.join("config/example.cfg")).unwrap(),
      "example=true"
    );
    let profile: Value =
      serde_json::from_slice(&fs::read(instance.join(SNAPSHOT_FILE_NAME)).unwrap()).unwrap();
    assert_eq!(
      profile["mmcPack"]["components"][1]["uid"],
      "example.bootstrap"
    );
    assert_eq!(profile["instanceCfg"]["name"], "Synthetic Pack");
    assert_eq!(profile["instanceCfg"]["OverrideJavaArgs"], "false");
    assert_eq!(
      resolved.client.main_class.as_deref(),
      Some("example.bootstrap.Main")
    );
    assert_eq!(
      resolved
        .client
        .component_profile
        .as_ref()
        .unwrap()
        .compatible_java_majors,
      [17, 21]
    );
    assert_eq!(resolved.client.libraries.len(), 2);
    assert_eq!(resolved.client.libraries[0].name, "test:dependency:2.0");
    assert_eq!(resolved.client.libraries[1].name, "test:bootstrap:1");
    assert!(instance.join("imported.jar").is_file());
    let round_trip: McClientInfo =
      serde_json::from_slice(&serde_json::to_vec(&resolved.client).unwrap()).unwrap();
    let paths =
      crate::launch::helpers::file_validator::get_nonnative_library_paths(&round_trip, &libraries)
        .unwrap();
    assert!(paths[1].is_file());
    assert!(!paths
      .iter()
      .any(|p| p.to_string_lossy().contains("installer")));
    let tasks = crate::launch::helpers::file_validator::get_invalid_library_files(
      &[],
      &libraries,
      &round_trip,
      true,
    )
    .await
    .unwrap();
    assert_eq!(tasks.len(), 2); // dependency + download-only installer, not bundled jar
    assert!(round_trip
      .arguments
      .unwrap()
      .jvm
      .iter()
      .any(|a| a.value == ["-Dexample=value"]));
  }
}

/// A pack restored from its published snapshot, with files fetched one by one,
/// must resolve to the same profile as the archive it was published from.
#[tokio::test]
async fn a_snapshot_restores_the_same_profile_as_its_archive() {
  let temp = Temp::new();
  let file = archive(&temp, ".minecraft");
  let client = reqwest::Client::builder().no_proxy().build().unwrap();
  let mut imported = ResolvedProfile::from_archive(&client, &file)
    .await
    .unwrap()
    .unwrap();
  imported.client.id = "imported".into();
  imported
    .materialize(&file, &temp.0.join("libraries"), &temp.0.join("imported"))
    .unwrap();
  let snapshot: ComponentSnapshot =
    serde_json::from_slice(&fs::read(temp.0.join("imported").join(SNAPSHOT_FILE_NAME)).unwrap())
      .unwrap();

  // What a campus version carries: patches and libraries as plain files.
  let mut staged = StagedFiles::default();
  let files = temp.0.join("staged");
  fs::create_dir_all(&files).unwrap();
  for (uid, raw) in &snapshot.local_patches {
    let path = files.join(format!("{uid}.json"));
    fs::write(&path, serde_json::to_vec(raw).unwrap()).unwrap();
    staged.files.insert(format!("patches/{uid}.json"), path);
  }
  for library in &snapshot.local_libraries {
    let path = files.join(&library.filename);
    fs::write(
      &path,
      fs::read(temp.0.join("libraries").join(&library.path)).unwrap(),
    )
    .unwrap();
    staged
      .files
      .insert(format!("libraries/{}", library.filename), path);
  }
  let components: Vec<MultiMcComponent> =
    serde_json::from_value(snapshot.mmc_pack["components"].clone()).unwrap();
  let cfg: HashMap<String, String> = snapshot
    .instance_cfg
    .iter()
    .map(|(k, v)| (k.clone(), v.clone()))
    .collect();
  let mut restored = ResolvedProfile::resolve(
    &client,
    None,
    &components,
    1,
    String::new(),
    cfg,
    snapshot.mmc_pack.clone(),
    &mut staged,
  )
  .await
  .unwrap();
  restored.client.id = "imported".into();
  restored
    .materialize_from(
      &mut staged,
      &temp.0.join("libraries-2"),
      &temp.0.join("restored"),
    )
    .unwrap();

  assert_eq!(restored.client.main_class, imported.client.main_class);
  let names = |info: &McClientInfo| -> Vec<String> {
    info.libraries.iter().map(|l| l.name.clone()).collect()
  };
  assert_eq!(names(&restored.client), names(&imported.client));
  assert!(temp.0.join("restored/imported.jar").is_file());
  // The restored instance can be exported again without loss.
  let again: ComponentSnapshot =
    serde_json::from_slice(&fs::read(temp.0.join("restored").join(SNAPSHOT_FILE_NAME)).unwrap())
      .unwrap();
  assert_eq!(again.mmc_pack, snapshot.mmc_pack);
  assert_eq!(again.local_patches, snapshot.local_patches);
  assert_eq!(again.local_libraries, snapshot.local_libraries);
}

#[tokio::test]
async fn corrupt_multimc_is_not_silently_treated_as_a_standard_pack() {
  let temp = Temp::new();
  let path = temp.0.join("bad.zip");
  let mut zip = zip::ZipWriter::new(File::create(&path).unwrap());
  zip
    .start_file("mmc-pack.json", SimpleFileOptions::default())
    .unwrap();
  zip.write_all(b"not json").unwrap();
  zip.finish().unwrap();
  assert!(
    ResolvedProfile::from_archive(&reqwest::Client::new(), &File::open(path).unwrap())
      .await
      .is_err()
  );
}

#[test]
fn last_matching_library_rule_wins() {
  let temp = Temp::new();
  let file = archive(&temp, ".minecraft");
  let mut zip = ZipFiles::new(&file, "pack/").unwrap();
  let raw = serde_json::json!({"name":"test:excluded:1", "rules":[{"action":"allow"},{"action":"disallow","os":{"name":host_os()}}]});
  assert!(
    normalize_library(&raw, &mut zip, Some(&temp.0), &mut Vec::new())
      .unwrap()
      .is_none()
  );
}

#[tokio::test]
async fn modrinth_overrides_do_not_change_the_detected_pack_format() {
  let temp = Temp::new();
  let path = temp.0.join("modrinth.zip");
  let mut zip = zip::ZipWriter::new(File::create(&path).unwrap());
  zip
    .start_file("modrinth.index.json", SimpleFileOptions::default())
    .unwrap();
  zip.write_all(br#"{"versionId":"1","name":"Other format","files":[],"dependencies":{"minecraft":"1.20.1"}}"#).unwrap();
  zip
    .start_file("overrides/mmc-pack.json", SimpleFileOptions::default())
    .unwrap();
  zip.write_all(b"not a pack manifest").unwrap();
  zip.finish().unwrap();
  assert!(
    ResolvedProfile::from_archive(&reqwest::Client::new(), &File::open(path).unwrap())
      .await
      .unwrap()
      .is_none()
  );
}

#[tokio::test]
async fn natives_obey_exclusions_and_order_and_propagate_errors() {
  let temp = Temp::new();
  let libraries = temp.0.join("libraries");
  let natives = temp.0.join("natives");
  fs::create_dir_all(&libraries).unwrap();
  let mut info = McClientInfo::default();
  for (name, contents) in [("first", "first"), ("second", "second")] {
    let filename = format!("{name}.jar");
    let mut zip = zip::ZipWriter::new(File::create(libraries.join(&filename)).unwrap());
    for entry in ["native.dll", "META-INF/MANIFEST.MF", "exclude.txt"] {
      zip.start_file(entry, SimpleFileOptions::default()).unwrap();
      zip.write_all(contents.as_bytes()).unwrap();
    }
    zip.finish().unwrap();
    info.libraries.push(LibrariesValue {
      name: format!("test:{name}:1"),
      natives: Some(HashMap::from([(host_os().into(), "native".into())])),
      downloads: Some(LibrariesDownloads {
        classifiers: Some(HashMap::from([(
          "native".into(),
          DownloadsArtifact {
            path: filename,
            ..Default::default()
          },
        )])),
        ..Default::default()
      }),
      extract: Some(LibrariesExtract {
        exclude: Some(vec!["exclude.txt".into()]),
      }),
      ..Default::default()
    });
  }
  crate::launch::helpers::file_validator::extract_native_libraries(
    &info, &libraries, &natives, false, false,
  )
  .await
  .unwrap();
  assert_eq!(
    fs::read_to_string(natives.join("native.dll")).unwrap(),
    "second"
  );
  assert!(!natives.join("exclude.txt").exists());
  assert!(!natives.join("META-INF").exists());
  fs::write(libraries.join("second.jar"), b"invalid zip").unwrap();
  assert!(
    crate::launch::helpers::file_validator::extract_native_libraries(
      &info, &libraries, &natives, false, false
    )
    .await
    .is_err()
  );
}

#[test]
fn declared_download_path_and_absolute_url_are_preserved() {
  let temp = Temp::new();
  let file = archive(&temp, ".minecraft");
  let mut zip = ZipFiles::new(&file, "pack/").unwrap();
  let raw = serde_json::json!({"name":"test:dependency:1", "MMC-absoluteUrl":"https://example.invalid/custom.jar", "downloads":{"artifact":{"path":"custom/dependency.jar"}}});
  let lib = normalize_library(&raw, &mut zip, Some(&temp.0), &mut Vec::new())
    .unwrap()
    .unwrap();
  let artifact = lib.downloads.unwrap().artifact.unwrap();
  assert_eq!(artifact.path, "custom/dependency.jar");
  assert_eq!(artifact.url, "https://example.invalid/custom.jar");
}

fn native_library(artifact: Value, classifiers: Value) -> Value {
  serde_json::json!({
    "name": "test:platform:1",
    "natives": { (host_os()): "natives-test" },
    "extract": { "exclude": ["META-INF/"] },
    "downloads": { "artifact": artifact, "classifiers": classifiers }
  })
}

#[test]
fn component_architecture_rules_and_native_keys_select_the_same_classifier() {
  let temp = Temp::new();
  let file = archive(&temp, ".minecraft");
  let mut zip = ZipFiles::new(&file, "pack/").unwrap();
  let arch = match std::env::consts::ARCH {
    "x86_64" => "x64",
    "aarch64" => "arm64",
    "arm" => "arm32",
    arch => arch,
  };
  let platform = format!("{}-{arch}", host_os());
  let raw = serde_json::json!({
    "name":"test:graphics:1", "rules":[{"action":"allow","os":{"name":host_os(),"arch":arch}}],
    "natives":{(host_os()):"generic", (platform):"specific"},
    "downloads":{"classifiers":{"generic":{"path":"other.jar"}, "specific":{"path":"host.jar"}}}
  });
  let lib = normalize_library(&raw, &mut zip, Some(&temp.0), &mut Vec::new())
    .unwrap()
    .unwrap();
  let selected = lib.downloads.unwrap().classifiers.unwrap();
  assert_eq!(selected.len(), 1);
  assert_eq!(selected["specific"].path, "host.jar");
}

#[test]
fn a_real_native_library_keeps_its_declared_artifact_and_selected_classifier() {
  let temp = Temp::new();
  let file = archive(&temp, ".minecraft");
  let mut zip = ZipFiles::new(&file, "pack/").unwrap();
  // Shaped like the LWJGL platform libraries of a GTNH-style 1.7.10 pack.
  let raw = native_library(
    serde_json::json!({"path":"test/platform/1/platform-1.jar","url":"https://libraries.example/platform-1.jar","sha1":"aa","size":3}),
    serde_json::json!({
      "natives-test": {"path":"test/platform/1/platform-1-natives-test.jar","url":"https://libraries.example/n.jar","sha1":"bb","size":4},
      "natives-elsewhere": {"path":"test/platform/1/platform-1-natives-elsewhere.jar","url":"https://libraries.example/e.jar"}
    }),
  );
  let lib = normalize_library(&raw, &mut zip, Some(&temp.0), &mut Vec::new())
    .unwrap()
    .unwrap();
  let downloads = lib.downloads.unwrap();
  assert_eq!(
    downloads.artifact.unwrap().path,
    "test/platform/1/platform-1.jar"
  );
  let classifiers = downloads.classifiers.unwrap();
  assert_eq!(classifiers.keys().collect::<Vec<_>>(), ["natives-test"]);
  assert_eq!(
    classifiers["natives-test"].path,
    "test/platform/1/platform-1-natives-test.jar"
  );
  assert_eq!(classifiers["natives-test"].sha1, "bb");
}

#[test]
fn a_native_library_artifact_cannot_leave_the_libraries_directory() {
  let temp = Temp::new();
  let file = archive(&temp, ".minecraft");
  let mut zip = ZipFiles::new(&file, "pack/").unwrap();
  let selected = serde_json::json!({"natives-test": {"path":"test/platform/1/platform-1-natives-test.jar","url":"https://libraries.example/n.jar"}});
  for path in [
    "../../../evil.jar",
    "/evil.jar",
    "C:/evil.jar",
    "C:evil.jar",
    "a\\..\\evil.jar",
    "dir/../../evil.jar",
  ] {
    let raw = native_library(
      serde_json::json!({"path":path,"url":"https://libraries.example/x.jar"}),
      selected.clone(),
    );
    assert!(
      normalize_library(&raw, &mut zip, Some(&temp.0), &mut Vec::new()).is_err(),
      "artifact path {path:?} was accepted"
    );
  }
  // A bad URL on the artifact is refused like the classifier's.
  let raw = native_library(
    serde_json::json!({"path":"a/b.jar","url":"file:///etc/passwd"}),
    selected,
  );
  assert!(normalize_library(&raw, &mut zip, Some(&temp.0), &mut Vec::new()).is_err());
}

#[test]
fn unselected_native_classifiers_with_unsafe_paths_are_dropped() {
  let temp = Temp::new();
  let file = archive(&temp, ".minecraft");
  let mut zip = ZipFiles::new(&file, "pack/").unwrap();
  let raw = native_library(
    serde_json::json!({"path":"test/platform/1/platform-1.jar"}),
    serde_json::json!({
      "natives-test": {"path":"test/platform/1/platform-1-natives-test.jar","url":"https://libraries.example/n.jar"},
      "natives-elsewhere": {"path":"../../../evil.jar","url":"https://libraries.example/e.jar"}
    }),
  );
  let lib = normalize_library(&raw, &mut zip, Some(&temp.0), &mut Vec::new())
    .unwrap()
    .unwrap();
  let classifiers = lib.downloads.unwrap().classifiers.unwrap();
  assert_eq!(classifiers.keys().collect::<Vec<_>>(), ["natives-test"]);
}

/// A pack whose only component is Minecraft with the given main jar and
/// download-only files; nothing else about it matters.
fn pack_with(temp: &Temp, main_jar: Value, maven_files: Value) -> File {
  let path = temp.0.join("custom.zip");
  let mut zip = zip::ZipWriter::new(File::create(&path).unwrap());
  let entries = vec![
    ("pack/mmc-pack.json", serde_json::json!({"formatVersion":1,"components":[{"uid":"net.minecraft","version":"1.7.10"}]}).to_string()),
    ("pack/instance.cfg", "name=Custom".to_string()),
    ("pack/patches/net.minecraft.json", serde_json::json!({"uid":"net.minecraft","version":"1.7.10","mainClass":"original.Main","mainJar":main_jar,"mavenFiles":maven_files,"assetIndex":{"id":"test","url":"https://example.invalid/assets.json"},"minecraftArguments":"--username ${auth_player_name}"}).to_string()),
  ];
  for (name, text) in entries {
    zip.start_file(name, SimpleFileOptions::default()).unwrap();
    zip.write_all(text.as_bytes()).unwrap();
  }
  zip.finish().unwrap();
  File::open(path).unwrap()
}

async fn materialize_custom(
  temp: &Temp,
  main_jar: Value,
  maven_files: Value,
) -> USTBLResult<ResolvedProfile> {
  let file = pack_with(temp, main_jar, maven_files);
  let client = reqwest::Client::builder().no_proxy().build().unwrap();
  let mut resolved = ResolvedProfile::from_archive(&client, &file)
    .await?
    .unwrap();
  resolved.client.id = "imported".into();
  resolved.materialize(&file, &temp.0.join("libraries"), &temp.0.join("imported"))?;
  Ok(resolved)
}

#[tokio::test]
async fn a_native_main_jar_cannot_copy_a_file_from_outside_the_libraries_directory() {
  let temp = Temp::new();
  fs::create_dir_all(temp.0.join("libraries")).unwrap();
  // `libraries/../secret.jar` is `<temp>/secret.jar`: the file the old code copied.
  fs::write(temp.0.join("secret.jar"), "local secret").unwrap();
  let main_jar = serde_json::json!({
    "name": "test:client:1",
    "natives": { (host_os()): "natives-test" },
    "downloads": { "artifact": { "path": "../secret.jar" } }
  });
  let result = materialize_custom(&temp, main_jar, serde_json::json!([])).await;
  assert!(result.is_err());
  assert!(!temp.0.join("imported/imported.jar").exists());
}

#[tokio::test]
async fn a_native_download_only_file_cannot_name_a_path_outside_the_libraries_directory() {
  let temp = Temp::new();
  let main_jar =
    serde_json::json!({"name":"test:client:1","url":"https://example.invalid/client.jar"});
  let evil = native_library(
    serde_json::json!({"path":"../../../evil.jar","url":"https://example.invalid/evil.jar"}),
    serde_json::json!({"natives-test": {"url":"https://example.invalid/n.jar"}}),
  );
  assert!(
    materialize_custom(&temp, main_jar.clone(), serde_json::json!([evil]))
      .await
      .is_err()
  );
  // The same file with an ordinary path still imports, and keeps that path.
  let fine = native_library(
    serde_json::json!({"path":"test/platform/1/platform-1.jar","url":"https://example.invalid/p.jar"}),
    serde_json::json!({"natives-test": {"url":"https://example.invalid/n.jar"}}),
  );
  let temp = Temp::new();
  let resolved = materialize_custom(&temp, main_jar, serde_json::json!([fine]))
    .await
    .unwrap();
  let maven = resolved.client.component_profile.unwrap().maven_files;
  assert_eq!(maven.len(), 1);
  assert_eq!(maven[0].path, "test/platform/1/platform-1.jar");
}

#[test]
fn forge_wrapper_uses_download_only_installer_and_primary_jar() {
  let mut info = McClientInfo {
    libraries: vec![LibrariesValue {
      name: "io.github.zekerzhayard:ForgeWrapper:1.6.0".into(),
      ..Default::default()
    }],
    arguments: Some(Default::default()),
    component_profile: Some(ComponentLaunchProfile {
      maven_files: vec![DownloadsArtifact {
        path: "net/minecraftforge/forge/1/forge-1-installer.jar".into(),
        ..Default::default()
      }],
      ..Default::default()
    }),
    ..Default::default()
  };
  add_wrapper_arguments(&mut info).unwrap();
  let args = &info.arguments.unwrap().jvm;
  assert!(args
    .iter()
    .any(|a| a.value == ["-Dforgewrapper.minecraft=${primary_jar}"]));
  assert!(args.iter().any(|a| a.value == ["-Dforgewrapper.installer=${library_directory}/net/minecraftforge/forge/1/forge-1-installer.jar"]));
  assert_eq!(info.libraries.len(), 1);
}

#[test]
fn platform_specific_profile_requires_reimport_on_another_platform() {
  let mut profile = ComponentLaunchProfile {
    platform: ComponentLaunchProfile::current_platform(),
    ..Default::default()
  };
  assert!(profile.validate_platform().is_ok());
  profile.platform = "other-platform".into();
  assert!(profile.validate_platform().is_err());
}

/// Opt-in integration check against a user's archive; never redistribute it.
#[tokio::test]
#[ignore = "set USTBL_MULTIMC_TEST_ARCHIVE to a real MultiMC archive"]
async fn real_archive_resolves_to_a_persisted_launch_profile() {
  let temp = Temp::new();
  let file =
    File::open(std::env::var("USTBL_MULTIMC_TEST_ARCHIVE").expect("archive path")).unwrap();
  let mut resolved = ResolvedProfile::from_archive(&reqwest::Client::new(), &file)
    .await
    .unwrap()
    .unwrap();
  resolved.client.id = "integration".into();
  resolved
    .materialize(&file, &temp.0.join("libraries"), &temp.0.join("instance"))
    .unwrap();
  assert!(resolved.client.main_class.is_some());
  assert!(resolved.client.downloads.contains_key("client"));
  if let Ok(output) = std::env::var("USTBL_MULTIMC_TEST_OUTPUT") {
    fs::write(output, serde_json::to_vec_pretty(&resolved.client).unwrap()).unwrap();
  }
  println!(
    "entry={:?}, java={:?}, libraries={}",
    resolved.client.main_class,
    resolved.client.component_profile,
    resolved.client.libraries.len()
  );
}

#[tokio::test]
#[ignore = "fetches pinned component metadata from Prism; no game binaries"]
async fn remote_fabric_and_forge_metadata_resolve_without_local_patches() {
  let client = reqwest::Client::builder()
    .timeout(std::time::Duration::from_secs(30))
    .build()
    .unwrap();
  for (uid, version, main) in [
    (
      "net.fabricmc.fabric-loader",
      "0.16.14",
      "net.fabricmc.loader.impl.launch.knot.KnotClient",
    ),
    (
      "net.minecraftforge",
      "47.4.0",
      "io.github.zekerzhayard.forgewrapper.installer.Main",
    ),
  ] {
    let temp = Temp::new();
    let path = temp.0.join("remote.zip");
    let mut zip = zip::ZipWriter::new(File::create(&path).unwrap());
    zip
      .start_file("mmc-pack.json", SimpleFileOptions::default())
      .unwrap();
    zip.write_all(serde_json::json!({"formatVersion":1,"components":[{"uid":"net.minecraft","version":"1.20.1"},{"uid":uid,"version":version}]}).to_string().as_bytes()).unwrap();
    zip
      .start_file("instance.cfg", SimpleFileOptions::default())
      .unwrap();
    zip.write_all(b"name=Remote test").unwrap();
    zip.finish().unwrap();
    let file = File::open(path).unwrap();
    let mut resolved = ResolvedProfile::from_archive(&client, &file)
      .await
      .unwrap()
      .unwrap();
    resolved.client.id = "remote".into();
    resolved
      .materialize(&file, &temp.0.join("libraries"), &temp.0.join("instance"))
      .unwrap();
    assert_eq!(resolved.client.main_class.as_deref(), Some(main));
    assert_eq!(resolved.client.type_, "release");
    let profile = resolved.client.component_profile.as_ref().unwrap();
    assert_eq!(profile.compatible_java_majors, [17]);
    assert!(resolved
      .client
      .arguments
      .as_ref()
      .unwrap()
      .game
      .iter()
      .any(|a| a
        .value
        .first()
        .is_some_and(|v| v == "--quickPlaySingleplayer")));
    if uid == "net.fabricmc.fabric-loader" {
      assert!(resolved
        .client
        .libraries
        .iter()
        .any(|l| l.name.starts_with("net.fabricmc:intermediary:1.20.1")));
    } else {
      assert!(profile
        .maven_files
        .iter()
        .any(|a| a.path.ends_with("-installer.jar")));
    }
    println!(
      "{uid} {version}: entry={main}, libraries={}, download-only={}",
      resolved.client.libraries.len(),
      profile.maven_files.len()
    );
  }
}
