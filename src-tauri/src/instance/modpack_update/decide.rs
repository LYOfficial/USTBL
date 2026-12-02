//! The update decision of one managed path, as a pure function.
//!
//! Given the remote's policy for the path (ship / ignore / delete /
//! unmentioned), the baseline entry and what sits on disk, `decide` answers
//! three things: what to do with the file, whether the player has to answer a
//! conflict, and what the next baseline entry is. It never touches the disk:
//! the caller feeds it comparison keys and reads the actions out of the
//! result. A first install is the same decision with an empty baseline.
//!
//! The content rules are the tables of 《整合包发布三态与本地忽略-方案》§5.1
//! and §5.3, the disabled-state rules §5.2. The remote side of a shipped file
//! arrives through [`ShipInput`], so `decide` itself stays free of remote
//! plumbing. A managed file whose remote also ships it goes through the
//! existing three-way comparison instead (`decide_ship_managed`).

use super::diff::FileKey;
use crate::instance::helpers::modpack::baseline::BaselineFile;

/// What the new version says about one path.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Policy {
  /// It ships the file.
  Ship,
  /// The file is left alone and its baseline entry goes dormant.
  Ignore,
  /// The file is deleted, whatever it contains.
  Delete,
  /// Nothing is said; an unmentioned managed file is removed.
  Unmentioned,
}

/// The remote's side of a shipped file. `disabled: None` means the remote has
/// no opinion on the disabled state (Modrinth/CurseForge); `once` marks a
/// file that is only ever written by the first install.
#[derive(Debug, PartialEq, Eq, Clone)]
pub struct ShipInput {
  pub key: FileKey,
  pub disabled: Option<bool>,
  pub once: bool,
}

/// The baseline entry of the path.
#[derive(Debug, PartialEq, Eq, Clone)]
pub enum Base {
  None,
  Managed {
    key: FileKey,
    disabled: bool,
  },
  Dormant {
    key: Option<FileKey>,
    disabled: bool,
  },
}

/// What is on disk for the path. `disabled` says which filename variant the
/// content sits at: `false` for `<path>`, `true` for `<path>.disabled`.
#[derive(Debug, PartialEq, Eq, Clone)]
pub enum Local {
  Absent,
  Present {
    key: FileKey,
    disabled: bool,
  },
  /// Both variants exist at once; keys are (enabled, disabled).
  Both {
    enabled: FileKey,
    disabled: FileKey,
  },
}

/// Everything one path's decision needs.
#[derive(Debug, PartialEq, Eq, Clone)]
pub struct DecisionInput<'a> {
  pub policy: Policy,
  /// The remote key; present exactly when `policy` is `Ship`.
  pub remote: Option<&'a ShipInput>,
  pub base: Base,
  pub local: Local,
  /// Restore a managed file whose local changes were wholly ignored. The
  /// shipped content and disabled state win without a conflict.
  pub restore_whole: bool,
  /// Replace an ignored added file when the new version ships the same path.
  pub replace_added: bool,
}

/// Which filename variant the file ends up at after the decision.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Variant {
  Enabled,
  Disabled,
}

impl Variant {
  pub fn of_disabled(disabled: bool) -> Self {
    if disabled {
      Variant::Disabled
    } else {
      Variant::Enabled
    }
  }

  /// Whether this is the `.disabled` variant.
  pub fn disabled(&self) -> bool {
    matches!(self, Variant::Disabled)
  }
}

/// One concrete step on disk, before conflicts are answered.
#[derive(Debug, PartialEq, Eq, Clone)]
pub enum Action {
  /// Write the remote content at this variant. The content is fetched from
  /// the new version (or comes from an automatic merge).
  WriteRemote {
    key: FileKey,
    variant: Variant,
  },
  /// Move the local file to the other variant without changing its content.
  Rename {
    key: FileKey,
    variant: Variant,
  },
  /// Back up and delete both variants.
  Delete,
  /// The file goes dormant or its entry goes away; nothing is written.
  Retire,
  Nothing,
}

/// Why the player has to answer this path, as far as `decide` can tell on its
/// own. The caller maps these onto the conflict kinds of the update plan; a
/// text file's `Modified` conflict may still merge block by block there.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum DecisionConflict {
  /// A file the modpack never recorded sits where the new version wants one.
  UnmanagedFileInTheWay,
  /// A dormant file is managed again while the local content is neither the
  /// recorded nor the shipped one.
  Remanage,
  /// Edited here, but the new version no longer ships it.
  ModifiedRemovedRemotely,
  /// Deleted here, but the new version changed it.
  DeletedChangedRemotely,
  /// Edited here and changed by the new version.
  ModifiedChangedRemotely,
}

/// What the baseline records for the path after the update.
#[derive(Debug, PartialEq, Eq, Clone)]
pub enum NextBaseline {
  /// The entry stays exactly as it is.
  Unchanged,
  /// The entry goes away.
  Remove,
  /// The entry becomes this.
  Set(BaselineFile),
}

#[derive(Debug, PartialEq, Eq, Clone)]
pub struct Decision {
  pub action: Action,
  pub conflict: Option<DecisionConflict>,
  pub next: NextBaseline,
}

/// A decision that leaves file, answer and baseline untouched.
const UNTOUCHED: Decision = Decision {
  action: Action::Nothing,
  conflict: None,
  next: NextBaseline::Unchanged,
};

fn managed(path: &str, key: &FileKey, disabled: bool) -> NextBaseline {
  NextBaseline::Set(BaselineFile::managed(path, key.clone(), disabled))
}

fn dormant(path: &str, key: Option<FileKey>, disabled: bool) -> NextBaseline {
  NextBaseline::Set(BaselineFile::dormant(path, key, disabled))
}

/// The disabled state the file ends up with, by §5.2. Only consulted for
/// shipped files. `base_disabled` is the recorded value of a managed entry or
/// a dormant one with content; `local_disabled` the variant on disk, if any.
/// A conflict is settled at the variant this computes too: keeping the local
/// content still moves the file here when it sits at the other one.
pub(super) fn disabled_outcome(
  remote: Option<bool>,
  base_disabled: Option<bool>,
  local_disabled: Option<bool>,
) -> bool {
  match remote {
    Some(remote) => match base_disabled {
      Some(base) => match local_disabled {
        Some(local) if local != base => local,
        _ => remote,
      },
      None => local_disabled.unwrap_or(remote),
    },
    None => local_disabled.unwrap_or(false),
  }
}

/// The baseline's disabled value after the update: the remote's when it has
/// an opinion, the surviving local value otherwise.
fn disabled_record(remote: Option<bool>, local_disabled: Option<bool>) -> bool {
  remote.or(local_disabled).unwrap_or(false)
}

/// The key and variant of the local file. `Both` reads as the enabled one:
/// the caller errors out on `Both` before deciding whenever the remote or a
/// managed baseline involves the path.
fn local_parts(local: &Local) -> (Option<FileKey>, Option<bool>) {
  match local {
    Local::Absent => (None, None),
    Local::Present { key, disabled } => (Some(key.clone()), Some(*disabled)),
    Local::Both { enabled, .. } => (Some(enabled.clone()), Some(false)),
  }
}

/// One path's update decision. `path` only labels the next baseline entry.
pub fn decide(path: &str, input: &DecisionInput) -> Decision {
  match input.policy {
    Policy::Ship => {
      let ship = input.remote.expect("a ship policy carries the remote key");
      let replaced_added = input.replace_added
        && !matches!(input.base, Base::Managed { .. })
        && local_parts(&input.local)
          .0
          .is_some_and(|key| key != ship.key);
      if replaced_added {
        // The player already chose to leave this added file to the launcher.
        // Decide as if the path were empty, including the first-install rules.
        return decide(
          path,
          &DecisionInput {
            base: Base::None,
            local: Local::Absent,
            restore_whole: false,
            replace_added: false,
            ..input.clone()
          },
        );
      }
      if let Base::Managed { key, disabled } = &input.base {
        let (key, disabled) = (key.clone(), *disabled);
        decide_ship_managed(path, ship, key, disabled, input)
      } else if ship.once {
        decide_ship_once(path, ship, input)
      } else {
        decide_ship_unmanaged(path, ship, input)
      }
    }
    Policy::Ignore => decide_ignore(path, input),
    Policy::Delete => decide_delete(input),
    Policy::Unmentioned => decide_unmentioned(path, input),
  }
}

/// Ship × (no baseline, or a dormant one): §5.1 rows 1-3 and 5-7. Whether the
/// file is written, and to which variant, follows the remote key and §5.2.
fn decide_ship_unmanaged(path: &str, ship: &ShipInput, input: &DecisionInput) -> Decision {
  let (local_key, local_disabled) = local_parts(&input.local);
  let base_disabled = match &input.base {
    Base::Dormant { key, disabled } => key.as_ref().map(|_| *disabled),
    _ => None,
  };
  let outcome = disabled_outcome(ship.disabled, base_disabled, local_disabled);
  let record = disabled_record(ship.disabled, local_disabled);
  let next = || managed(path, &ship.key, record);
  let write_or_rename = |key: &FileKey| {
    if local_disabled == Some(outcome) {
      Action::Nothing
    } else {
      Action::Rename {
        key: key.clone(),
        variant: Variant::of_disabled(outcome),
      }
    }
  };
  match &local_key {
    None => Decision {
      action: Action::WriteRemote {
        key: ship.key.clone(),
        variant: Variant::of_disabled(outcome),
      },
      conflict: None,
      next: next(),
    },
    Some(key) if *key == ship.key => Decision {
      action: write_or_rename(key),
      conflict: None,
      next: next(),
    },
    Some(key) => match &input.base {
      Base::Dormant {
        key: Some(base_key),
        ..
      } if base_key == key => Decision {
        action: Action::WriteRemote {
          key: ship.key.clone(),
          variant: Variant::of_disabled(outcome),
        },
        conflict: None,
        next: next(),
      },
      Base::Dormant { key: Some(_), .. } => Decision {
        action: Action::Nothing,
        conflict: Some(DecisionConflict::Remanage),
        next: next(),
      },
      // A file in the way never had a recorded state, so its variant wins;
      // the remote's disabled opinion only lands in the baseline record.
      _ => Decision {
        action: Action::Nothing,
        conflict: Some(DecisionConflict::UnmanagedFileInTheWay),
        next: next(),
      },
    },
  }
}

/// §5.3: a `once` file is only ever written by the first install; afterwards
/// it goes dormant with its content, and the player may even delete it.
fn decide_ship_once(path: &str, ship: &ShipInput, input: &DecisionInput) -> Decision {
  let (local_key, local_disabled) = local_parts(&input.local);
  match &input.base {
    Base::Dormant { .. } => UNTOUCHED,
    Base::Managed { .. } => unreachable!("handled by decide_ship_managed"),
    Base::None => match &local_key {
      None => {
        let variant = Variant::of_disabled(ship.disabled.unwrap_or(false));
        Decision {
          action: Action::WriteRemote {
            key: ship.key.clone(),
            variant,
          },
          conflict: None,
          next: dormant(path, Some(ship.key.clone()), ship.disabled.unwrap_or(false)),
        }
      }
      Some(key) if *key == ship.key => Decision {
        action: Action::Nothing,
        conflict: None,
        next: dormant(
          path,
          Some(ship.key.clone()),
          local_disabled.unwrap_or(false),
        ),
      },
      Some(_) => Decision {
        action: Action::Nothing,
        conflict: None,
        next: dormant(path, None, false),
      },
    },
  }
}

/// Ship × managed baseline. The content side answers like the existing
/// three-way comparison (the whole-file conflicts of §6.1); text block merges
/// and their choices stay with the caller. A `once` file never moves again:
/// its entry goes dormant with the recorded content.
fn decide_ship_managed(
  path: &str,
  ship: &ShipInput,
  base_key: FileKey,
  base_disabled: bool,
  input: &DecisionInput,
) -> Decision {
  if ship.once {
    return Decision {
      action: Action::Retire,
      conflict: None,
      next: dormant(path, Some(base_key), base_disabled),
    };
  }
  let (local_key, local_disabled) = local_parts(&input.local);
  if input.restore_whole {
    // Ignore the local disabled change as well: §5.2 is evaluated as if the
    // local variant still matched the installed one.
    let outcome = disabled_outcome(ship.disabled, Some(base_disabled), Some(base_disabled));
    let record = disabled_record(ship.disabled, Some(base_disabled));
    let next = managed(path, &ship.key, record);
    let variant = Variant::of_disabled(outcome);
    let action = match &local_key {
      Some(key) if *key == ship.key && local_disabled == Some(outcome) => Action::Nothing,
      Some(key) if *key == ship.key => Action::Rename {
        key: key.clone(),
        variant,
      },
      _ => Action::WriteRemote {
        key: ship.key.clone(),
        variant,
      },
    };
    return Decision {
      action,
      conflict: None,
      next,
    };
  }
  let outcome = disabled_outcome(ship.disabled, Some(base_disabled), local_disabled);
  let record = disabled_record(ship.disabled, local_disabled);
  let next = managed(path, &ship.key, record);
  // The disabled variant the file should end up at, when it keeps its content.
  let settle_variant = |key: &FileKey| {
    if local_disabled == Some(outcome) {
      Action::Nothing
    } else {
      Action::Rename {
        key: key.clone(),
        variant: Variant::of_disabled(outcome),
      }
    }
  };
  match &local_key {
    None => Decision {
      action: Action::Nothing,
      // A file the player deleted stays deleted unless the new version
      // changed it; then the caller asks.
      conflict: (ship.key != base_key).then_some(DecisionConflict::DeletedChangedRemotely),
      next,
    },
    Some(key) => {
      if ship.key == base_key {
        // The remote did not touch the file: the local edit stays, only the
        // disabled state may move, and the entry records the remote's opinion.
        Decision {
          action: settle_variant(key),
          conflict: None,
          next,
        }
      } else if *key == base_key {
        Decision {
          action: Action::WriteRemote {
            key: ship.key.clone(),
            variant: Variant::of_disabled(outcome),
          },
          conflict: None,
          next,
        }
      } else if *key == ship.key {
        Decision {
          action: settle_variant(key),
          conflict: None,
          next,
        }
      } else {
        Decision {
          action: Action::Nothing,
          conflict: Some(DecisionConflict::ModifiedChangedRemotely),
          next,
        }
      }
    }
  }
}

fn decide_ignore(path: &str, input: &DecisionInput) -> Decision {
  match &input.base {
    Base::Managed { key, disabled } => Decision {
      action: Action::Retire,
      conflict: None,
      next: dormant(path, Some(key.clone()), *disabled),
    },
    _ => UNTOUCHED,
  }
}

fn decide_delete(input: &DecisionInput) -> Decision {
  Decision {
    action: if matches!(input.local, Local::Absent) {
      Action::Nothing
    } else {
      Action::Delete
    },
    conflict: None,
    next: NextBaseline::Remove,
  }
}

fn decide_unmentioned(path: &str, input: &DecisionInput) -> Decision {
  let _ = path;
  let Base::Managed { key, .. } = &input.base else {
    return UNTOUCHED;
  };
  let (local_key, _) = local_parts(&input.local);
  match &local_key {
    None => Decision {
      action: Action::Nothing,
      conflict: None,
      next: NextBaseline::Remove,
    },
    Some(local) if local == key || input.restore_whole => Decision {
      action: Action::Delete,
      conflict: None,
      next: NextBaseline::Remove,
    },
    Some(_) => Decision {
      action: Action::Nothing,
      conflict: Some(DecisionConflict::ModifiedRemovedRemotely),
      next: NextBaseline::Remove,
    },
  }
}

#[cfg(test)]
mod tests;
