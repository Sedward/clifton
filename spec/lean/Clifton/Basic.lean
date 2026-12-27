/-
# Clifton Basic Model (M0 seed)

This file defines the minimal executable model of Clifton's turn semantics:
keys, values, operations, batches, and a function-based state. It serves as
the seed for the Lean model of G2 (serial turns: the committed state equals
applying the committed batches in LSN order).
-/

/-- A key is an arbitrary byte sequence. -/
abbrev Key := List UInt8

/-- A value is an arbitrary byte sequence. -/
abbrev Value := List UInt8

/-- A single operation within a batch. -/
inductive Op : Type where
  | put    (k : Key) (v : Value) : Op
  | delete (k : Key) : Op
deriving Repr

/-- A batch is an ordered list of operations produced by one turn. -/
abbrev Batch := List Op

/-- A state is a function from keys to optional values. -/
def State := Key → Option Value

namespace State

/-- The empty state: every key maps to `none`. -/
def empty : State := fun _ => none

end State

/-- Apply a single operation to a state, producing a new state. -/
def applyOp (s : State) (op : Op) : State :=
  match op with
  | Op.put k v => fun key => if key = k then some v else s key
  | Op.delete k => fun key => if key = k then none else s key

/-- Apply a batch of operations to a state, in order. -/
def applyBatch (s : State) (batch : Batch) : State :=
  batch.foldl applyOp s

/-- Apply a log (a list of batches) to a state, in order. -/
def applyLog (s : State) (log : List Batch) : State :=
  log.foldl applyBatch s

/-- Applying an empty batch leaves the state unchanged. -/
theorem applyBatch_nil (s : State) : applyBatch s [] = s :=
  rfl

/-- Applying a concatenated log is equivalent to applying each part in sequence. -/
theorem applyLog_append (s : State) (l1 l2 : List Batch) : applyLog s (l1 ++ l2) = applyLog (applyLog s l1) l2 := by
  induction l1 generalizing s with
  | nil =>
    rfl
  | cons h t ih =>
    calc
      applyLog s ((h :: t) ++ l2) = applyLog s (h :: (t ++ l2)) := by simp
      _ = applyLog (applyBatch s h) (t ++ l2) := rfl
      _ = applyLog (applyLog (applyBatch s h) t) l2 := by rw [ih]
      _ = applyLog (applyLog s (h :: t)) l2 := rfl