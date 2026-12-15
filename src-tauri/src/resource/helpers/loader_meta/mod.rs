pub mod cleanroom;
pub mod fabric;
pub mod forge;
pub mod neoforge;
pub mod optifine;

use crate::error::USTBLResult;
use crate::resource::models::{ModLoaderResourceInfo, ResourceError, SourceType};
use std::future::Future;

// Empty is a legitimate answer for unsupported game versions, but a mirror
// may also be behind. Only settle on empty once every source has had a turn.
pub(crate) async fn first_available<F: Future<Output = USTBLResult<Vec<ModLoaderResourceInfo>>>>(
  priority: &[SourceType],
  fetch: impl Fn(SourceType) -> F,
) -> USTBLResult<Vec<ModLoaderResourceInfo>> {
  let mut empty = false;
  let mut error = ResourceError::NetworkError.into();
  for &source in priority {
    match fetch(source).await {
      Ok(items) if !items.is_empty() => return Ok(items),
      Ok(_) => empty = true,
      Err(e) => error = e,
    }
  }
  if empty {
    Ok(Vec::new())
  } else {
    Err(error)
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use SourceType::{BMCLAPIMirror, Official};

  #[tokio::test]
  async fn empty_or_broken_first_source_does_not_hide_versions() {
    for order in [[BMCLAPIMirror, Official], [Official, BMCLAPIMirror]] {
      for broken in [false, true] {
        let found = first_available(&order, |source| async move {
          if source == order[1] {
            Ok(vec![ModLoaderResourceInfo::default()])
          } else if broken {
            Err(ResourceError::ParseError.into())
          } else {
            Ok(vec![])
          }
        })
        .await
        .unwrap();
        assert_eq!(found.len(), 1);
      }
      assert!(first_available(&order, |_| async { Ok(vec![]) })
        .await
        .unwrap()
        .is_empty());
      assert!(first_available(&order, |_| async {
        Err(ResourceError::NetworkError.into())
      })
      .await
      .is_err());
    }
  }
}
