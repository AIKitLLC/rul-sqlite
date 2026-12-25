/-!
# Offline Lean 4 Soundness Certificates for `rul-sqlite`

Strictly offline verification artifacts (zero Mathlib, zero runtime or Cargo
dependency on Lean 4). Mirrors:
- `crates/interchange/src/range_reader.rs`: `RangePred`, `interval_may_match`,
  `i64_to_f64_floor`, `i64_to_f64_ceil`
- `crates/columns/src/refinement.rs`: `SafeInt53`, `MAX_SAFE_INT53 = 2^53`

Every proof below uses pure Lean 4 core (`Init` only).

Caveats:
1. The core interval model operates over totally ordered `Int`. For IEEE-754
   `f64` values, `intervalMayMatchOpt` models `NaN` / missing statistics via
   `Option.none`: missing/NaN bounds return `true` (fail-open, never
   false-prunes) while NaN predicate operands return `false` (no finite value
   compares ordered against NaN).
2. `i64ToF64Floor` / `i64ToF64Ceil` formalize the exact correction logic over
   an abstract `RoundingModel` capturing IEEE-754 round-to-nearest plus
   `next_down` / `next_up` monotonicity axioms.
3. Hardware/compiler IEEE-754 conformance is outside the `Int` model and is
   independently tested by Rust unit tests in `range_reader.rs` and
   `refinement.rs`.
-/

namespace RuliteProofs

-- ===========================================================================
-- 1. RangePred & interval_may_match soundness (zero false negatives)
-- ===========================================================================

inductive RangePred where
  | eq (v : Int)
  | gt (v : Int)
  | ge (v : Int)
  | lt (v : Int)
  | le (v : Int)
  | between (lo hi : Int)
  deriving Repr, DecidableEq

/-- Exact semantic satisfaction of a `RangePred` at ordered value `x`. -/
def predMatches (p : RangePred) (x : Int) : Prop :=
  match p with
  | .eq v => x = v
  | .gt v => x > v
  | .ge v => x ≥ v
  | .lt v => x < v
  | .le v => x ≤ v
  | .between lo hi => lo ≤ x ∧ x ≤ hi

/-- Executable zone-map check matching `range_reader::interval_may_match`
    for finite ordered bounds `[min, max]`. -/
def intervalMayMatch (min max : Int) (p : RangePred) : Bool :=
  match p with
  | .eq v => decide (v ≥ min ∧ v ≤ max)
  | .gt v => decide (max > v)
  | .ge v => decide (max ≥ v)
  | .lt v => decide (min < v)
  | .le v => decide (min ≤ v)
  | .between lo hi => decide (max ≥ lo ∧ min ≤ hi)

/-- Soundness (zero false negatives): if `x ∈ [min, max]` satisfies `p`, then
    `intervalMayMatch min max p = true` for every `RangePred` constructor. -/
theorem intervalMayMatch_sound (min max x : Int) (p : RangePred)
    (hmin : min ≤ x) (hmax : x ≤ max) (hp : predMatches p x) :
    intervalMayMatch min max p = true := by
  cases p with
  | eq v =>
    simp only [predMatches] at hp
    simp only [intervalMayMatch, decide_eq_true_eq]
    omega
  | gt v =>
    simp only [predMatches] at hp
    simp only [intervalMayMatch, decide_eq_true_eq]
    omega
  | ge v =>
    simp only [predMatches] at hp
    simp only [intervalMayMatch, decide_eq_true_eq]
    omega
  | lt v =>
    simp only [predMatches] at hp
    simp only [intervalMayMatch, decide_eq_true_eq]
    omega
  | le v =>
    simp only [predMatches] at hp
    simp only [intervalMayMatch, decide_eq_true_eq]
    omega
  | between lo hi =>
    simp only [predMatches] at hp
    simp only [intervalMayMatch, decide_eq_true_eq]
    omega

/-- Contrapositive (pruning safety): returning `false` rules out every
    value `x ∈ [min, max]`. -/
theorem intervalMayMatch_false_implies_no_match (min max x : Int) (p : RangePred)
    (hmin : min ≤ x) (hmax : x ≤ max)
    (hfalse : intervalMayMatch min max p = false) :
    ¬ predMatches p x := by
  intro hp
  have htrue := intervalMayMatch_sound min max x p hmin hmax hp
  rw [htrue] at hfalse
  cases hfalse

/-- NaN / missing-statistic extension (`Option.none` models `NaN` or absent
    Parquet column stats), matching `range_reader::interval_may_match`. -/
inductive RangePredOpt where
  | eq (v : Option Int)
  | gt (v : Option Int)
  | ge (v : Option Int)
  | lt (v : Option Int)
  | le (v : Option Int)
  | between (lo hi : Option Int)
  deriving Repr, DecidableEq

def predOptMatches (p : RangePredOpt) (x : Int) : Prop :=
  match p with
  | .eq (some v) => x = v
  | .gt (some v) => x > v
  | .ge (some v) => x ≥ v
  | .lt (some v) => x < v
  | .le (some v) => x ≤ v
  | .between (some lo) (some hi) => lo ≤ x ∧ x ≤ hi
  | _ => False

def intervalMayMatchOpt (min max : Option Int) (p : RangePredOpt) : Bool :=
  match min, max with
  | some loBound, some hiBound =>
    match p with
    | .eq (some v) => decide (v ≥ loBound ∧ v ≤ hiBound)
    | .gt (some v) => decide (hiBound > v)
    | .ge (some v) => decide (hiBound ≥ v)
    | .lt (some v) => decide (loBound < v)
    | .le (some v) => decide (loBound ≤ v)
    | .between (some lo) (some hi) => decide (hiBound ≥ lo ∧ loBound ≤ hi)
    | _ => false
  | _, _ => true

/-- Soundness with `NaN` / missing statistics: fail-open on absent bounds and
    never false-prunes any matching finite value. -/
theorem intervalMayMatchOpt_sound (min max : Option Int) (x : Int) (p : RangePredOpt)
    (hmin : ∀ loBound, min = some loBound → loBound ≤ x)
    (hmax : ∀ hiBound, max = some hiBound → x ≤ hiBound)
    (hp : predOptMatches p x) :
    intervalMayMatchOpt min max p = true := by
  cases min with
  | none => rfl
  | some loBound =>
    cases max with
    | none => rfl
    | some hiBound =>
      have hlo : loBound ≤ x := hmin loBound rfl
      have hhi : x ≤ hiBound := hmax hiBound rfl
      cases p with
      | eq v =>
        cases v with
        | none => cases hp
        | some v =>
          simp only [predOptMatches] at hp
          simp only [intervalMayMatchOpt, decide_eq_true_eq]
          omega
      | gt v =>
        cases v with
        | none => cases hp
        | some v =>
          simp only [predOptMatches] at hp
          simp only [intervalMayMatchOpt, decide_eq_true_eq]
          omega
      | ge v =>
        cases v with
        | none => cases hp
        | some v =>
          simp only [predOptMatches] at hp
          simp only [intervalMayMatchOpt, decide_eq_true_eq]
          omega
      | lt v =>
        cases v with
        | none => cases hp
        | some v =>
          simp only [predOptMatches] at hp
          simp only [intervalMayMatchOpt, decide_eq_true_eq]
          omega
      | le v =>
        cases v with
        | none => cases hp
        | some v =>
          simp only [predOptMatches] at hp
          simp only [intervalMayMatchOpt, decide_eq_true_eq]
          omega
      | between lo hi =>
        cases lo with
        | none => cases hp
        | some lo =>
          cases hi with
          | none => cases hp
          | some hi =>
            simp only [predOptMatches] at hp
            simp only [intervalMayMatchOpt, decide_eq_true_eq]
            omega

-- ===========================================================================
-- 2. `i64_to_f64_floor` / `i64_to_f64_ceil` enclosure invariant
-- ===========================================================================

/-- Abstract model of `v as f64` (`round`) together with `next_down` (`prev`)
    and `next_up` (`next`) satisfying IEEE-754 adjacent-value enclosure. -/
structure RoundingModel where
  round   : Int → Int
  prev    : Int → Int
  next    : Int → Int
  prev_le : ∀ v : Int, round v > v → prev (round v) ≤ v
  next_ge : ∀ v : Int, round v < v → v ≤ next (round v)

/-- Mirrors `range_reader::i64_to_f64_floor`. -/
def i64ToF64Floor (m : RoundingModel) (v : Int) : Int :=
  let f := m.round v
  if f > v then m.prev f else f

/-- Mirrors `range_reader::i64_to_f64_ceil`. -/
def i64ToF64Ceil (m : RoundingModel) (v : Int) : Int :=
  let f := m.round v
  if f < v then m.next f else f

theorem i64ToF64Floor_le (m : RoundingModel) (v : Int) :
    i64ToF64Floor m v ≤ v := by
  unfold i64ToF64Floor
  by_cases h : m.round v > v
  · rw [if_pos h]
    exact m.prev_le v h
  · rw [if_neg h]
    omega

theorem i64ToF64Ceil_ge (m : RoundingModel) (v : Int) :
    v ≤ i64ToF64Ceil m v := by
  unfold i64ToF64Ceil
  by_cases h : m.round v < v
  · rw [if_pos h]
    exact m.next_ge v h
  · rw [if_neg h]
    omega

/-- Combined enclosure: `[i64ToF64Floor m v, i64ToF64Ceil m v]` always encloses `v`. -/
theorem i64ToF64_enclosure (m : RoundingModel) (v : Int) :
    i64ToF64Floor m v ≤ v ∧ v ≤ i64ToF64Ceil m v :=
  ⟨i64ToF64Floor_le m v, i64ToF64Ceil_ge m v⟩

/-- End-to-end `Statistics::Int64` pruning soundness: rounding Parquet `i64`
    min/max statistics outward via floor/ceil preserves zero false negatives. -/
theorem i64_stats_pruning_sound (m : RoundingModel) (minI maxI x : Int) (p : RangePred)
    (hmin : minI ≤ x) (hmax : x ≤ maxI) (hp : predMatches p x) :
    intervalMayMatch (i64ToF64Floor m minI) (i64ToF64Ceil m maxI) p = true := by
  apply intervalMayMatch_sound (i64ToF64Floor m minI) (i64ToF64Ceil m maxI) x p
  · have hfl := i64ToF64Floor_le m minI
    omega
  · have hcl := i64ToF64Ceil_ge m maxI
    omega
  · exact hp

-- ===========================================================================
-- 3. `SafeInt53` range exactness (`[-2^53, 2^53]`)
-- ===========================================================================

/-- Mirrors `rulite_columns::refinement::MAX_SAFE_INT53 = 1_i128 << 53`. -/
def safeInt53Max : Int := 2 ^ 53
def safeInt53Min : Int := -(2 ^ 53)

/-- Mirrors `SafeInt53::new` range guard `(-MAX_SAFE_INT53..=MAX_SAFE_INT53).contains(&v)`. -/
def safeInt53Validate (v : Int) : Bool :=
  decide (safeInt53Min ≤ v ∧ v ≤ safeInt53Max)

theorem safeInt53Max_eq : safeInt53Max = 9007199254740992 := by decide
theorem safeInt53Min_eq : safeInt53Min = -9007199254740992 := by decide

/-- Exact characterization: `safeInt53Validate` accepts iff `v ∈ [-2^53, 2^53]`. -/
theorem safeInt53Validate_iff (v : Int) :
    safeInt53Validate v = true ↔ safeInt53Min ≤ v ∧ v ≤ safeInt53Max := by
  simp [safeInt53Validate, decide_eq_true_eq]

theorem safeInt53_accepts_max : safeInt53Validate safeInt53Max = true := by decide
theorem safeInt53_accepts_min : safeInt53Validate safeInt53Min = true := by decide
theorem safeInt53_rejects_above_max : safeInt53Validate (safeInt53Max + 1) = false := by decide
theorem safeInt53_rejects_below_min : safeInt53Validate (safeInt53Min - 1) = false := by decide

/-- Every integer strictly outside `[-2^53, 2^53]` is rejected. -/
theorem safeInt53_rejects_outside (v : Int)
    (h_out : v < safeInt53Min ∨ v > safeInt53Max) :
    safeInt53Validate v = false := by
  unfold safeInt53Validate
  simp only [decide_eq_false_iff_not]
  omega

/-- No-rounding / no-wraparound guarantee: for any IEEE-754 rounding model
    that is exact on `[-2^53, 2^53]`, accepted `SafeInt53` values roundtrip
    identically through both floor and ceil bounds. -/
theorem safeInt53_exact_roundtrip (m : RoundingModel) (v : Int)
    (h_exact : ∀ n : Int, safeInt53Min ≤ n ∧ n ≤ safeInt53Max → m.round n = n)
    (h_ok : safeInt53Validate v = true) :
    i64ToF64Floor m v = v ∧ i64ToF64Ceil m v = v := by
  have hbounds := (safeInt53Validate_iff v).mp h_ok
  have hr := h_exact v hbounds
  constructor
  · simp [i64ToF64Floor, hr]
  · simp [i64ToF64Ceil, hr]

end RuliteProofs
