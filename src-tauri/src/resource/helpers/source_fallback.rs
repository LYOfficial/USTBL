use crate::error::USTBLResult;
use crate::resource::models::ResourceError;
use std::future::Future;

// Empty is a legitimate answer for unsupported game versions, but a mirror
// may also be behind. Only settle on empty once every source has had a turn.
pub(crate) async fn first_available<S: Copy, T, F: Future<Output = USTBLResult<Vec<T>>>>(
  priority: &[S],
  fetch: impl Fn(S) -> F,
) -> USTBLResult<Vec<T>> {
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
  use crate::resource::models::SourceType::{BMCLAPIMirror, Official};

  #[tokio::test]
  async fn empty_or_broken_first_source_does_not_hide_versions() {
    for order in [[BMCLAPIMirror, Official], [Official, BMCLAPIMirror]] {
      for broken in [false, true] {
        let found = first_available(&order, |source| async move {
          if source == order[1] {
            Ok(vec![1])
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
      assert!(first_available(&order, |_| async { Ok(Vec::<u8>::new()) })
        .await
        .unwrap()
        .is_empty());
      assert!(first_available(&order, |_| async {
        Err::<Vec<u8>, _>(ResourceError::NetworkError.into())
      })
      .await
      .is_err());
    }
  }
}
