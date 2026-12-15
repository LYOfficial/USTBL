use super::*;

fn key(tag: &str) -> FileKey {
  FileKey {
    sha1: tag.into(),
    size: tag.len() as u64,
  }
}

const R: &str = "remote";
const B: &str = "base";
const L: &str = "local";
const P: &str = "p";

fn ship(tag: &str, disabled: Option<bool>) -> ShipInput {
  ShipInput {
    key: key(tag),
    disabled,
    once: false,
  }
}

fn ship_once(tag: &str, disabled: Option<bool>) -> ShipInput {
  ShipInput {
    key: key(tag),
    disabled,
    once: true,
  }
}

fn input<'a>(
  policy: Policy,
  remote: Option<&'a ShipInput>,
  base: Base,
  local: Local,
) -> DecisionInput<'a> {
  DecisionInput {
    policy,
    remote,
    base,
    local,
    restore_whole: false,
    replace_added: false,
  }
}

fn write_remote(tag: &str, disabled: bool) -> Action {
  Action::WriteRemote {
    key: key(tag),
    variant: Variant::of_disabled(disabled),
  }
}

fn rename(tag: &str, disabled: bool) -> Action {
  Action::Rename {
    key: key(tag),
    variant: Variant::of_disabled(disabled),
  }
}

fn managed_entry(tag: &str, disabled: bool) -> NextBaseline {
  managed(P, &key(tag), disabled)
}

fn dormant_entry(tag: Option<&str>, disabled: bool) -> NextBaseline {
  dormant(P, tag.map(key), disabled)
}

fn decision(action: Action, conflict: Option<DecisionConflict>, next: NextBaseline) -> Decision {
  Decision {
    action,
    conflict,
    next,
  }
}

const SHIP_RD: Policy = Policy::Ship;

// ---- §5.1: ship × (no baseline | contentless dormant) ---------------

#[test]
fn ship_without_baseline_installs_when_absent() {
  for base in [
    Base::None,
    Base::Dormant {
      key: None,
      disabled: false,
    },
  ] {
    for (rd, want_variant) in [(Some(false), false), (Some(true), true), (None, false)] {
      let remote = ship(R, rd);
      let actual = decide(
        P,
        &input(SHIP_RD, Some(&remote), base.clone(), Local::Absent),
      );
      assert_eq!(
        actual,
        decision(
          write_remote(R, want_variant),
          None,
          managed_entry(R, rd.unwrap_or(false))
        ),
        "rd={rd:?}"
      );
    }
  }
}

#[test]
fn ship_without_baseline_does_not_rewrite_matching_content() {
  for base in [
    Base::None,
    Base::Dormant {
      key: None,
      disabled: true,
    },
  ] {
    for variant in [false, true] {
      let remote = ship(R, None);
      let actual = decide(
        P,
        &input(
          SHIP_RD,
          Some(&remote),
          base.clone(),
          Local::Present {
            key: key(R),
            disabled: variant,
          },
        ),
      );
      // The remote has no opinion, so the local variant is kept and recorded.
      assert_eq!(
        actual,
        decision(Action::Nothing, None, managed_entry(R, variant))
      );
    }
    // The remote asks for disabled while the file sits enabled: without a
    // recorded state the local variant wins, so nothing moves but the
    // baseline records the remote's opinion.
    let remote = ship(R, Some(true));
    let actual = decide(
      P,
      &input(
        SHIP_RD,
        Some(&remote),
        base.clone(),
        Local::Present {
          key: key(R),
          disabled: false,
        },
      ),
    );
    assert_eq!(
      actual,
      decision(Action::Nothing, None, managed_entry(R, true))
    );
  }
  // With a recorded state the local one matches, the remote's applies: the
  // file flips to its disabled name.
  let remote = ship(R, Some(true));
  let actual = decide(
    P,
    &input(
      SHIP_RD,
      Some(&remote),
      Base::Dormant {
        key: Some(key(R)),
        disabled: false,
      },
      Local::Present {
        key: key(R),
        disabled: false,
      },
    ),
  );
  assert_eq!(
    actual,
    decision(rename(R, true), None, managed_entry(R, true))
  );
}

#[test]
fn ship_without_baseline_conflicts_on_a_foreign_file() {
  for base in [
    Base::None,
    Base::Dormant {
      key: None,
      disabled: false,
    },
  ] {
    for variant in [false, true] {
      let remote = ship(R, Some(false));
      let actual = decide(
        P,
        &input(
          SHIP_RD,
          Some(&remote),
          base.clone(),
          Local::Present {
            key: key(L),
            disabled: variant,
          },
        ),
      );
      assert_eq!(
        actual,
        decision(
          Action::Nothing,
          Some(DecisionConflict::UnmanagedFileInTheWay),
          managed_entry(R, false)
        ),
        "variant={variant}"
      );
    }
  }
}

// ---- §5.1: ship × dormant with content --------------------------------

#[test]
fn ship_over_content_dormant_installs_or_stays_or_updates_or_conflicts() {
  let dormant_base = || Base::Dormant {
    key: Some(key(B)),
    disabled: false,
  };
  // L absent → install.
  let remote = ship(R, Some(false));
  assert_eq!(
    decide(
      P,
      &input(SHIP_RD, Some(&remote), dormant_base(), Local::Absent)
    ),
    decision(write_remote(R, false), None, managed_entry(R, false))
  );
  // L ≡ R → nothing.
  assert_eq!(
    decide(
      P,
      &input(
        SHIP_RD,
        Some(&remote),
        dormant_base(),
        Local::Present {
          key: key(R),
          disabled: false,
        },
      ),
    ),
    decision(Action::Nothing, None, managed_entry(R, false))
  );
  // L ≡ B → update to R, no prompt.
  assert_eq!(
    decide(
      P,
      &input(
        SHIP_RD,
        Some(&remote),
        dormant_base(),
        Local::Present {
          key: key(B),
          disabled: false,
        },
      ),
    ),
    decision(write_remote(R, false), None, managed_entry(R, false))
  );
  // L other → remanage conflict.
  assert_eq!(
    decide(
      P,
      &input(
        SHIP_RD,
        Some(&remote),
        dormant_base(),
        Local::Present {
          key: key(L),
          disabled: false,
        },
      ),
    ),
    decision(
      Action::Nothing,
      Some(DecisionConflict::Remanage),
      managed_entry(R, false)
    )
  );
}

// ---- §5.1: ship × managed ----------------------------------------------

#[test]
fn ship_over_managed_keeps_local_edits_when_the_remote_did_not_move() {
  let managed_base = |d| Base::Managed {
    key: key(B),
    disabled: d,
  };
  let remote = ship(B, None);
  for variant in [false, true] {
    let actual = decide(
      P,
      &input(
        SHIP_RD,
        Some(&remote),
        managed_base(false),
        Local::Present {
          key: key(L),
          disabled: variant,
        },
      ),
    );
    // Content stays; only the recorded disabled follows the local variant.
    assert_eq!(
      actual,
      decision(Action::Nothing, None, managed_entry(B, variant))
    );
  }
}

#[test]
fn ship_over_managed_updates_an_untouched_file_and_merges_disabled() {
  let managed_base = |d| Base::Managed {
    key: key(B),
    disabled: d,
  };
  // Local ≡ B, remote asks for disabled: write the new file disabled.
  let remote = ship(R, Some(true));
  assert_eq!(
    decide(
      P,
      &input(
        SHIP_RD,
        Some(&remote),
        managed_base(false),
        Local::Present {
          key: key(B),
          disabled: false,
        },
      ),
    ),
    decision(write_remote(R, true), None, managed_entry(R, true))
  );
  // The player already disabled it themselves: the variant stays local's.
  let remote = ship(R, Some(false));
  assert_eq!(
    decide(
      P,
      &input(
        SHIP_RD,
        Some(&remote),
        managed_base(false),
        Local::Present {
          key: key(B),
          disabled: true,
        },
      ),
    ),
    decision(write_remote(R, true), None, managed_entry(R, false))
  );
}

#[test]
fn ship_over_managed_leaves_a_deleted_file_alone_unless_the_remote_moved() {
  let managed_base = || Base::Managed {
    key: key(B),
    disabled: false,
  };
  let same = ship(B, None);
  assert_eq!(
    decide(
      P,
      &input(SHIP_RD, Some(&same), managed_base(), Local::Absent)
    ),
    decision(Action::Nothing, None, managed_entry(B, false))
  );
  let moved = ship(R, None);
  assert_eq!(
    decide(
      P,
      &input(SHIP_RD, Some(&moved), managed_base(), Local::Absent)
    ),
    decision(
      Action::Nothing,
      Some(DecisionConflict::DeletedChangedRemotely),
      managed_entry(R, false)
    )
  );
}

#[test]
fn ship_over_managed_recognizes_local_matches_and_conflicts_the_rest() {
  let managed_base = || Base::Managed {
    key: key(B),
    disabled: false,
  };
  let remote = ship(R, None);
  // Already at the new content.
  assert_eq!(
    decide(
      P,
      &input(
        SHIP_RD,
        Some(&remote),
        managed_base(),
        Local::Present {
          key: key(R),
          disabled: false,
        },
      ),
    ),
    decision(Action::Nothing, None, managed_entry(R, false))
  );
  // Changed on both sides.
  assert_eq!(
    decide(
      P,
      &input(
        SHIP_RD,
        Some(&remote),
        managed_base(),
        Local::Present {
          key: key(L),
          disabled: false,
        },
      ),
    ),
    decision(
      Action::Nothing,
      Some(DecisionConflict::ModifiedChangedRemotely),
      managed_entry(R, false)
    )
  );
}

#[test]
fn ship_over_managed_once_only_retires_the_entry() {
  let managed_base = |d| Base::Managed {
    key: key(B),
    disabled: d,
  };
  let remote = ship_once(R, Some(true));
  for base_disabled in [false, true] {
    for local in [
      Local::Absent,
      Local::Present {
        key: key(B),
        disabled: false,
      },
      Local::Present {
        key: key(L),
        disabled: true,
      },
    ] {
      let actual = decide(
        P,
        &input(SHIP_RD, Some(&remote), managed_base(base_disabled), local),
      );
      assert_eq!(
        actual,
        decision(Action::Retire, None, dormant_entry(Some(B), base_disabled))
      );
    }
  }
}

// ---- §5.1: ignore / delete / unmentioned --------------------------------

#[test]
fn ignore_retires_a_managed_entry_and_leaves_the_rest() {
  let remote_none: Option<&ShipInput> = None;
  let managed_base = Base::Managed {
    key: key(B),
    disabled: true,
  };
  for local in [
    Local::Absent,
    Local::Present {
      key: key(B),
      disabled: false,
    },
    Local::Present {
      key: key(L),
      disabled: true,
    },
  ] {
    assert_eq!(
      decide(
        P,
        &input(Policy::Ignore, remote_none, managed_base.clone(), local)
      ),
      decision(Action::Retire, None, dormant_entry(Some(B), true))
    );
  }
  for base in [
    Base::None,
    Base::Dormant {
      key: Some(key(B)),
      disabled: false,
    },
  ] {
    assert_eq!(
      decide(P, &input(Policy::Ignore, remote_none, base, Local::Absent)),
      UNTOUCHED
    );
  }
}

#[test]
fn delete_removes_whichever_variant_exists() {
  let remote_none: Option<&ShipInput> = None;
  for base in [
    Base::None,
    Base::Managed {
      key: key(B),
      disabled: false,
    },
    Base::Dormant {
      key: None,
      disabled: false,
    },
  ] {
    for (local, action) in [
      (Local::Absent, Action::Nothing),
      (
        Local::Present {
          key: key(L),
          disabled: false,
        },
        Action::Delete,
      ),
      (
        Local::Present {
          key: key(L),
          disabled: true,
        },
        Action::Delete,
      ),
      (
        Local::Both {
          enabled: key(L),
          disabled: key(B),
        },
        Action::Delete,
      ),
    ] {
      assert_eq!(
        decide(P, &input(Policy::Delete, remote_none, base.clone(), local)),
        decision(action, None, NextBaseline::Remove)
      );
    }
  }
}

#[test]
fn unmentioned_removes_a_managed_entry_by_the_players_answer() {
  let remote_none: Option<&ShipInput> = None;
  let managed_base = || Base::Managed {
    key: key(B),
    disabled: false,
  };
  // Absent: nothing to delete, the entry still goes.
  assert_eq!(
    decide(
      P,
      &input(
        Policy::Unmentioned,
        remote_none,
        managed_base(),
        Local::Absent
      )
    ),
    decision(Action::Nothing, None, NextBaseline::Remove)
  );
  // Untouched content: deleted without asking.
  for variant in [false, true] {
    assert_eq!(
      decide(
        P,
        &input(
          Policy::Unmentioned,
          remote_none,
          managed_base(),
          Local::Present {
            key: key(B),
            disabled: variant,
          },
        ),
      ),
      decision(Action::Delete, None, NextBaseline::Remove),
      "variant={variant}"
    );
  }
  // Edited: the conflict decides; the entry goes either way.
  assert_eq!(
    decide(
      P,
      &input(
        Policy::Unmentioned,
        remote_none,
        managed_base(),
        Local::Present {
          key: key(L),
          disabled: false,
        },
      ),
    ),
    decision(
      Action::Nothing,
      Some(DecisionConflict::ModifiedRemovedRemotely),
      NextBaseline::Remove
    )
  );
  // Only the disabled state differs from the baseline: it still counts as
  // unchanged content and is deleted without a prompt.
  let managed_disabled = Base::Managed {
    key: key(B),
    disabled: true,
  };
  assert_eq!(
    decide(
      P,
      &input(
        Policy::Unmentioned,
        remote_none,
        managed_disabled,
        Local::Present {
          key: key(B),
          disabled: false,
        },
      ),
    ),
    decision(Action::Delete, None, NextBaseline::Remove)
  );
}

#[test]
fn unmentioned_leaves_dormant_and_unknown_files_alone() {
  let remote_none: Option<&ShipInput> = None;
  for base in [
    Base::None,
    Base::Dormant {
      key: Some(key(B)),
      disabled: false,
    },
    Base::Dormant {
      key: None,
      disabled: false,
    },
  ] {
    for local in [
      Local::Absent,
      Local::Present {
        key: key(L),
        disabled: false,
      },
    ] {
      assert_eq!(
        decide(
          P,
          &input(Policy::Unmentioned, remote_none, base.clone(), local)
        ),
        UNTOUCHED
      );
    }
  }
}

// ---- §5.3: once ---------------------------------------------------------

#[test]
fn once_installs_records_or_remembers_without_writing() {
  let remote = ship_once(R, Some(true));
  // Nothing there: install disabled, remember as dormant with content.
  assert_eq!(
    decide(P, &input(SHIP_RD, Some(&remote), Base::None, Local::Absent)),
    decision(write_remote(R, true), None, dormant_entry(Some(R), true))
  );
  // Already there with the same content: nothing to write; the local
  // variant is recorded.
  for variant in [false, true] {
    assert_eq!(
      decide(
        P,
        &input(
          SHIP_RD,
          Some(&remote),
          Base::None,
          Local::Present {
            key: key(R),
            disabled: variant,
          },
        ),
      ),
      decision(Action::Nothing, None, dormant_entry(Some(R), variant))
    );
  }
  // Something else sits there: keep it, remember "seen" without content.
  assert_eq!(
    decide(
      P,
      &input(
        SHIP_RD,
        Some(&remote),
        Base::None,
        Local::Present {
          key: key(L),
          disabled: false,
        },
      ),
    ),
    decision(Action::Nothing, None, dormant_entry(None, false))
  );
}

#[test]
fn once_never_moves_a_dormant_file_again() {
  let remote = ship_once(R, None);
  for base in [
    Base::Dormant {
      key: Some(key(R)),
      disabled: true,
    },
    Base::Dormant {
      key: None,
      disabled: false,
    },
  ] {
    for local in [
      Local::Absent,
      Local::Present {
        key: key(R),
        disabled: false,
      },
      Local::Present {
        key: key(L),
        disabled: true,
      },
    ] {
      assert_eq!(
        decide(P, &input(SHIP_RD, Some(&remote), base.clone(), local)),
        UNTOUCHED
      );
    }
  }
}

// ---- §5.2: disabled-state three-way --------------------------------------

#[test]
fn disabled_outcome_is_a_no_conflict_three_way() {
  // The remote has no opinion: the local variant wins; a fresh install is
  // enabled.
  assert_eq!(disabled_outcome(None, Some(false), Some(true)), true);
  assert_eq!(disabled_outcome(None, Some(true), Some(false)), false);
  assert_eq!(disabled_outcome(None, None, Some(true)), true);
  assert_eq!(disabled_outcome(None, None, None), false);
  // The remote has an opinion and the player kept the recorded state: the
  // remote wins. The player changed it: theirs wins.
  assert_eq!(disabled_outcome(Some(true), Some(false), Some(false)), true);
  assert_eq!(disabled_outcome(Some(false), Some(false), Some(true)), true);
  assert_eq!(disabled_outcome(Some(true), Some(false), Some(true)), true);
  assert_eq!(disabled_outcome(Some(true), Some(false), None), true);
  // The baseline never recorded it: the local variant wins, else the
  // remote's.
  assert_eq!(disabled_outcome(Some(true), None, Some(false)), false);
  assert_eq!(disabled_outcome(Some(true), None, None), true);
}

// ---- the exhaustive oracle -----------------------------------------------

fn all_keys() -> [FileKey; 4] {
  [key("k0"), key("k1"), key("k2"), key("k3")]
}

fn all_ship_inputs() -> Vec<ShipInput> {
  let mut inputs = Vec::new();
  for key in all_keys() {
    for disabled in [None, Some(false), Some(true)] {
      for once in [false, true] {
        inputs.push(ShipInput {
          key: key.clone(),
          disabled,
          once,
        });
      }
    }
  }
  inputs
}

fn all_bases() -> Vec<Base> {
  let mut bases = vec![Base::None];
  for key in all_keys() {
    for disabled in [false, true] {
      bases.push(Base::Managed {
        key: key.clone(),
        disabled,
      });
    }
  }
  bases.push(Base::Dormant {
    key: None,
    disabled: false,
  });
  bases.push(Base::Dormant {
    key: None,
    disabled: true,
  });
  for key in all_keys() {
    for disabled in [false, true] {
      bases.push(Base::Dormant {
        key: Some(key.clone()),
        disabled,
      });
    }
  }
  bases
}

fn all_locals() -> Vec<Local> {
  let mut locals = vec![Local::Absent];
  for key in all_keys() {
    for disabled in [false, true] {
      locals.push(Local::Present {
        key: key.clone(),
        disabled,
      });
    }
  }
  for (i, enabled) in all_keys().iter().enumerate() {
    for disabled_key in all_keys().iter().skip(i + 1) {
      locals.push(Local::Both {
        enabled: enabled.clone(),
        disabled: disabled_key.clone(),
      });
    }
  }
  locals
}

/// The §5.1/§5.3 tables and §5.2, spelled out once more as a second,
/// independent reading. Every combination of policy, baseline and local
/// state without local ignores must agree with `decide`.
fn oracle(path: &str, input: &DecisionInput) -> Decision {
  let (local_key, local_disabled) = local_parts(&input.local);
  let entry = |key: &FileKey, disabled: bool| managed(path, key, disabled);
  match input.policy {
    Policy::Ignore => match &input.base {
      Base::Managed { key, disabled } => decision(
        Action::Retire,
        None,
        dormant(path, Some(key.clone()), *disabled),
      ),
      _ => UNTOUCHED,
    },
    Policy::Delete => decision(
      if local_key.is_some() {
        Action::Delete
      } else {
        Action::Nothing
      },
      None,
      NextBaseline::Remove,
    ),
    Policy::Unmentioned => match &input.base {
      Base::Managed { key, .. } => match &local_key {
        None => decision(Action::Nothing, None, NextBaseline::Remove),
        Some(local) if local == key => decision(Action::Delete, None, NextBaseline::Remove),
        Some(_) => decision(
          Action::Nothing,
          Some(DecisionConflict::ModifiedRemovedRemotely),
          NextBaseline::Remove,
        ),
      },
      _ => UNTOUCHED,
    },
    Policy::Ship => {
      let ship = input.remote.unwrap();
      if ship.once {
        return match &input.base {
          Base::Dormant { .. } => UNTOUCHED,
          Base::Managed { key, disabled } => decision(
            Action::Retire,
            None,
            dormant(path, Some(key.clone()), *disabled),
          ),
          Base::None => match &local_key {
            None => {
              let disabled = ship.disabled.unwrap_or(false);
              decision(
                write_remote_key(&ship.key, disabled),
                None,
                dormant(path, Some(ship.key.clone()), disabled),
              )
            }
            Some(key) if *key == ship.key => decision(
              Action::Nothing,
              None,
              dormant(
                path,
                Some(ship.key.clone()),
                local_disabled.unwrap_or(false),
              ),
            ),
            Some(_) => decision(Action::Nothing, None, dormant(path, None, false)),
          },
        };
      }
      let base_disabled = match &input.base {
        Base::Managed { disabled, .. } => Some(*disabled),
        Base::Dormant { key, disabled } => key.as_ref().map(|_| *disabled),
        Base::None => None,
      };
      let outcome = disabled_outcome(ship.disabled, base_disabled, local_disabled);
      let record = disabled_record(ship.disabled, local_disabled);
      let next = entry(&ship.key, record);
      match &input.base {
        Base::None | Base::Dormant { key: None, .. } => match &local_key {
          None => decision(write_remote_key(&ship.key, outcome), None, next),
          Some(key) if *key == ship.key => decision(
            rename_unless_there(key, outcome, local_disabled),
            None,
            next,
          ),
          Some(_) => decision(
            Action::Nothing,
            Some(DecisionConflict::UnmanagedFileInTheWay),
            next,
          ),
        },
        Base::Dormant {
          key: Some(base_key),
          ..
        } => {
          let base_key = base_key.clone();
          match &local_key {
            None => decision(write_remote_key(&ship.key, outcome), None, next),
            Some(key) if *key == ship.key => decision(
              rename_unless_there(key, outcome, local_disabled),
              None,
              next,
            ),
            Some(key) if *key == base_key => {
              decision(write_remote_key(&ship.key, outcome), None, next)
            }
            Some(_) => decision(Action::Nothing, Some(DecisionConflict::Remanage), next),
          }
        }
        Base::Managed { key: base_key, .. } => {
          let base_key = base_key.clone();
          match &local_key {
            None => decision(
              Action::Nothing,
              (ship.key != base_key).then_some(DecisionConflict::DeletedChangedRemotely),
              next,
            ),
            Some(key) => {
              if ship.key == base_key {
                decision(
                  rename_unless_there(key, outcome, local_disabled),
                  None,
                  next,
                )
              } else if *key == base_key {
                decision(write_remote_key(&ship.key, outcome), None, next)
              } else if *key == ship.key {
                decision(
                  rename_unless_there(key, outcome, local_disabled),
                  None,
                  next,
                )
              } else {
                decision(
                  Action::Nothing,
                  Some(DecisionConflict::ModifiedChangedRemotely),
                  next,
                )
              }
            }
          }
        }
      }
    }
  }
}

fn write_remote_key(key: &FileKey, disabled: bool) -> Action {
  Action::WriteRemote {
    key: key.clone(),
    variant: Variant::of_disabled(disabled),
  }
}

fn rename_unless_there(key: &FileKey, outcome: bool, local_disabled: Option<bool>) -> Action {
  if local_disabled == Some(outcome) {
    Action::Nothing
  } else {
    Action::Rename {
      key: key.clone(),
      variant: Variant::of_disabled(outcome),
    }
  }
}

#[test]
fn every_combination_matches_the_tables() {
  let path = "config/a.toml";
  let mut count = 0usize;
  for base in all_bases() {
    for local in all_locals() {
      // The non-ship policies carry no remote input.
      for policy in [Policy::Ignore, Policy::Delete, Policy::Unmentioned] {
        let input = DecisionInput {
          policy,
          remote: None,
          base: base.clone(),
          local: local.clone(),
          restore_whole: false,
          replace_added: false,
        };
        let actual = decide(path, &input);
        assert_eq!(
          actual,
          oracle(path, &input),
          "policy={policy:?} base={base:?} local={local:?}"
        );
        count += 1;
      }
      for remote in all_ship_inputs() {
        let input = DecisionInput {
          policy: Policy::Ship,
          remote: Some(&remote),
          base: base.clone(),
          local: local.clone(),
          restore_whole: false,
          replace_added: false,
        };
        let actual = decide(path, &input);
        assert_eq!(
          actual,
          oracle(path, &input),
          "remote={remote:?} base={base:?} local={local:?}"
        );
        count += 1;
      }
    }
  }
  // Every combination answered exactly once, and the run really covered the
  // full product.
  assert!(count > 7_000);
}
