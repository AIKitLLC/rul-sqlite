import Lake
open Lake DSL

package «rulite_proofs» where
  -- Strictly offline verification package; zero Mathlib, zero Cargo/runtime dependency.

@[default_target]
lean_lib «RuliteProofs» where
  -- Pure Lean 4 core (Init only).
