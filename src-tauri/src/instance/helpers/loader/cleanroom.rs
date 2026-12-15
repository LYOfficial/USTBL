use crate::instance::helpers::client_json::McClientInfo;
use semver::Version;

pub const FOUNDATION: &str = "top.outlands.foundation.boot.Foundation";

/// The outer loader of a Relauncher instance is Forge. Inspect the actual
/// runtime rather than using the instance's name, origin or Forge version.
pub fn runtime_version(client: &McClientInfo) -> Option<&str> {
  if client.main_class.as_deref() != Some(FOUNDATION)
    || !client
      .libraries
      .iter()
      .any(|lib| lib.name.starts_with("top.outlands:foundation:"))
  {
    return None;
  }
  client.libraries.iter().find_map(|lib| {
    lib
      .name
      .strip_prefix("com.cleanroommc:cleanroom:")?
      .split(':')
      .next()
      .filter(|v| !v.is_empty())
  })
}

/// Older Cleanroom installers inherit vanilla's Java 8 requirement. Follow
/// SJMCL's 0.5.0-alpha boundary even when the installer omits javaVersion.
pub fn minimum_java(version: &str) -> i32 {
  match Version::parse(version) {
    Ok(v) if v < Version::parse("0.5.0-alpha").unwrap() => 21,
    _ => 25,
  }
}

pub fn remove_legacy_libraries(client: &mut McClientInfo) {
  client.libraries.retain(|lib| {
    !lib.name.starts_with("org.lwjgl.lwjgl:")
      && !matches!(
        lib.name.as_str(),
        "net.java.dev.jna:platform:3.4.0" | "com.ibm.icu:icu4j-core-mojang:51.2"
      )
  });
}
