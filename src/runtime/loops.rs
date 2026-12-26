//! Shared bounded loop frames. The hosts keep transport and cancellation policy.
use super::*;
use crate::ast::{InputType, LoopKind};

#[cfg(not(target_arch = "wasm32"))]
pub(super) const MAX_LOOP_ITERATIONS: usize = 1_000_000;
#[cfg(target_arch = "wasm32")]
pub(super) const MAX_LOOP_ITERATIONS: usize = 100_000;

/// A resolved `for each` input is not an array or a text list.
#[derive(Debug, Default)]
pub struct ForEachInputTypeError {
    /// Source line when the invalid value was found during validation.
    pub line: Option<usize>,
}

pub(super) fn at_line(mut error: anyhow::Error, line: usize) -> anyhow::Error {
    if let Some(error) = error.downcast_mut::<ForEachInputTypeError>() {
        error.line = Some(line);
    }
    error
}

impl std::fmt::Display for ForEachInputTypeError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("for each requires a JSON array or list of text")
    }
}
impl std::error::Error for ForEachInputTypeError {}

pub(super) fn repeat_count(value: &Value) -> Result<usize> {
    match value {
        Value::Integer(count) if *count >= 0 => usize::try_from(*count)
            .map_err(|_| anyhow!("repeat count is too large for this platform")),
        Value::Integer(_) => bail!("repeat count must be non-negative"),
        _ => bail!("repeat count requires an integer"),
    }
}

fn repeat_count_with_limit(value: &Value, limit: usize) -> Result<usize> {
    let count = repeat_count(value)?;
    if count > limit {
        bail!("loop iteration budget of {limit} exceeded");
    }
    Ok(count)
}
fn list_items(value: &Value) -> Result<&[Value]> {
    let Value::List(items) = value else {
        return Err(ForEachInputTypeError::default().into());
    };
    Ok(items)
}

pub(super) fn element_type(
    value: &Value,
    types: &BTreeMap<String, InputType>,
) -> Result<InputType> {
    let is_text_item = |item: &Value| match item {
        Value::String(text) => !text.contains('\0'),
        Value::Reference(name) => types.get(name).is_none_or(|kind| *kind == InputType::Text),
        _ => false,
    };
    match value {
        Value::Reference(name) => match types.get(name).copied() {
            // A Never binding has no runtime value to iterate. Treat a nested
            // loop over it as empty too, preserving validation of its body.
            Some(InputType::Never) => Ok(InputType::Never),
            Some(InputType::TextList) => Ok(InputType::Text),
            Some(InputType::IntegerList) => Ok(InputType::Integer),
            Some(InputType::UnsignedIntegerList) => Ok(InputType::UnsignedInteger),
            Some(InputType::UsizeList) => Ok(InputType::Usize),
            Some(InputType::JsonList) => Ok(InputType::Json),
            Some(InputType::Json) => Ok(InputType::Json),
            Some(kind) => bail!("for each requires a list or JSON array, {name:?} is {kind}"),
            // Untyped component bindings retain the historical text-list
            // interpretation. Declared JSON inputs opt into general values.
            None => Ok(InputType::Text),
        },
        Value::List(items)
            if items.iter().any(|item| {
                matches!(item, Value::Reference(name) if types.get(name) == Some(&InputType::Never))
            }) =>
        {
            Ok(InputType::Never)
        }
        Value::List(items) if items.is_empty() => Ok(InputType::Never),
        Value::List(items) if items.iter().all(is_text_item) => Ok(InputType::Text),
        Value::List(items)
            if items.iter().all(|item| match item {
                Value::Number(number) => number
                    .as_u64()
                    .is_some_and(|value| value <= usize::MAX as u64),
                Value::Reference(name) => types.get(name) == Some(&InputType::Usize),
                _ => false,
            }) =>
        {
            Ok(InputType::Usize)
        }
        Value::List(items)
            if items.iter().all(|item| match item {
                Value::Number(number) => number.as_u64().is_some(),
                Value::Reference(name) => types.get(name) == Some(&InputType::UnsignedInteger),
                _ => false,
            }) =>
        {
            Ok(InputType::UnsignedInteger)
        }
        Value::List(items)
            if items.iter().all(|item| match item {
                Value::Integer(_) => true,
                Value::Reference(name) => types.get(name) == Some(&InputType::Integer),
                _ => false,
            }) =>
        {
            Ok(InputType::Integer)
        }
        Value::List(items)
            if items.iter().all(|item| match item {
                Value::Bool(_) => true,
                Value::Reference(name) => types.get(name) == Some(&InputType::Boolean),
                _ => false,
            }) =>
        {
            Ok(InputType::Boolean)
        }
        Value::List(_) => Ok(InputType::Json),
        _ => Err(ForEachInputTypeError::default().into()),
    }
}

/// Validate the header even when its body can never run.
pub(super) fn validate(kind: &LoopKind, flow: &control::FlowState) -> Result<()> {
    match kind {
        LoopKind::Repeat { count } => {
            check_value(count, &flow.names)?;
            match count {
                Value::Reference(name)
                    if flow.types.get(name).is_none_or(|kind| {
                        *kind == InputType::Integer || *kind == InputType::Never
                    }) => {}
                Value::Reference(_) => bail!("repeat count requires an integer"),
                value => {
                    repeat_count(value)?;
                }
            }
        }
        LoopKind::ForEach { binding, values } => {
            if flow.names.contains(binding) {
                bail!("iteration binding {binding:?} is already defined");
            }
            check_value(values, &flow.names)?;
            element_type(values, &flow.types)?;
        }
        LoopKind::While { condition } => {
            control::validate_condition(condition, &flow.names, &flow.types)?
        }
        // The command's applet and arguments are validated by the caller, which
        // owns the registry; a command loop has no values to check here.
        LoopKind::WhileCommand { .. } => {}
    }
    Ok(())
}

/// Check known inputs before any native or filesystem effects. Unknown results
/// retain references and are checked when the loop is entered.
pub(super) fn preflight(
    kind: &LoopKind,
    values: &BTreeMap<String, Value>,
    limit: Option<usize>,
) -> Result<()> {
    match kind {
        LoopKind::Repeat { count } => {
            let known = if !contains_reference(count) {
                Some(std::borrow::Cow::Borrowed(count))
            } else if let Value::Reference(name) = count {
                values.get(name).map(std::borrow::Cow::Borrowed)
            } else {
                resolve(count, values).ok().map(std::borrow::Cow::Owned)
            };
            if let Some(value) = known {
                if let Some(limit) = limit {
                    repeat_count_with_limit(&value, limit)?;
                } else {
                    repeat_count(&value)?;
                }
            }
        }
        LoopKind::ForEach { values: source, .. } => {
            if !contains_reference(source) {
                list_items(source)?;
            } else if let Value::Reference(name) = source {
                if let Some(value) = values.get(name) {
                    list_items(value)?;
                }
            } else if let Ok(value) = resolve(source, values) {
                list_items(&value)?;
            }
        }
        LoopKind::While { condition } => {
            let left = resolve(&condition.left, values).ok();
            let right = resolve(&condition.right, values).ok();
            if let (Some(left), Some(right)) = (left, right) {
                let resolved = crate::ast::Condition {
                    left,
                    right,
                    negated: condition.negated,
                    operator: condition.operator,
                };
                control::validate_condition(&resolved, &BTreeSet::new(), &BTreeMap::new())?;
                control::evaluate(&resolved, &BTreeMap::new())?;
            }
        }
        LoopKind::WhileCommand { .. } => {}
    }
    Ok(())
}

enum Iterations {
    Repeat(usize),
    ForEach {
        binding: String,
        /// Immutable shared snapshot of the loop's items so checkpoints and
        /// element-record lookups borrow from the same allocation without
        /// cloning every item twice per iteration.
        items: std::sync::Arc<Vec<Value>>,
        /// Offset of the next item to yield from `items`.
        next_index: usize,
        /// Items yielded so far, including those restored from a checkpoint.
        taken: usize,
        /// Index into `items` for the item the loop body is running now.
        current_index: Option<usize>,
    },
    While,
}
struct Frame {
    header: usize,
    outer: BTreeSet<String>,
    /// Names introduced inside this loop body, learned from the first cleanup
    /// scan. Later boundaries remove only these names instead of scanning
    /// every live binding; any divergence falls back to a full scan that
    /// merges into this cache, so dynamic and restored scopes keep exact behavior.
    locals: Option<Vec<String>>,
    iterations: Iterations,
    entered: usize,
    job_parent: usize,
    job_scope: Option<usize>,
    /// Full-scan cleanups performed for this frame (test builds only).
    #[cfg(test)]
    full_scans: usize,
}
pub(super) struct LoopStack {
    frames: Vec<Frame>,
    limit: usize,
    shared_entered: Option<usize>,
}
impl Default for LoopStack {
    fn default() -> Self {
        Self::with_limit(MAX_LOOP_ITERATIONS)
    }
}
/// Runs a `while run <command>` header check: the invocation, the expected
/// outcome and the current bindings. Returns whether the outcome matched.
pub(super) type CommandCheck<'a> =
    dyn FnMut(&crate::ast::Invocation, bool, &BTreeMap<String, Value>) -> Result<bool> + 'a;

impl LoopStack {
    #[cfg(target_arch = "wasm32")]
    pub fn depth(&self) -> usize {
        self.frames.len()
    }

    pub fn with_limit(limit: usize) -> Self {
        Self::with_policy(limit, false)
    }

    pub fn with_policy(limit: usize, legacy_shared: bool) -> Self {
        Self {
            frames: Vec::new(),
            limit,
            shared_entered: legacy_shared.then_some(0),
        }
    }

    /// Enter or re-check a loop whose header has no command condition.
    #[cfg(test)]
    pub fn header(
        &mut self,
        index: usize,
        kind: &LoopKind,
        bindings: &mut BTreeMap<String, Value>,
    ) -> Result<bool> {
        self.header_with_commands(index, kind, bindings, &mut |_, _, _| {
            bail!("command loop headers need a runtime to run their command")
        })
    }

    pub fn header_with_commands(
        &mut self,
        index: usize,
        kind: &LoopKind,
        bindings: &mut BTreeMap<String, Value>,
        command: &mut CommandCheck<'_>,
    ) -> Result<bool> {
        if self.frames.last().is_none_or(|frame| frame.header != index) {
            let iterations = match kind {
                LoopKind::Repeat { count } => {
                    let count_value = if let Value::Reference(name) = count {
                        std::borrow::Cow::Borrowed(
                            bindings
                                .get(name)
                                .ok_or_else(|| anyhow!("undefined result {name:?}"))?,
                        )
                    } else if !contains_reference(count) {
                        std::borrow::Cow::Borrowed(count)
                    } else {
                        std::borrow::Cow::Owned(resolve(count, bindings)?)
                    };
                    Iterations::Repeat(repeat_count_with_limit(&count_value, self.limit)?)
                }
                LoopKind::ForEach { binding, values } => {
                    if bindings.contains_key(binding) {
                        bail!("iteration binding {binding:?} is already defined");
                    }
                    let items = match values {
                        Value::Reference(name) => match bindings.get(name) {
                            Some(Value::List(items)) => std::sync::Arc::new(items.clone()),
                            Some(_) => bail!("for each requires a JSON array or list of text"),
                            None => bail!("undefined result {name:?}"),
                        },
                        other => {
                            let resolved = resolve(other, bindings)?;
                            let Value::List(items) = resolved else {
                                bail!("for each requires a JSON array or list of text");
                            };
                            std::sync::Arc::new(items)
                        }
                    };
                    Iterations::ForEach {
                        binding: binding.clone(),
                        items,
                        next_index: 0,
                        taken: 0,
                        current_index: None,
                    }
                }
                LoopKind::While { .. } | LoopKind::WhileCommand { .. } => Iterations::While,
            };
            self.frames.push(Frame {
                header: index,
                outer: bindings.keys().cloned().collect(),
                locals: None,
                iterations,
                entered: 0,
                job_parent: 0,
                job_scope: None,
                #[cfg(test)]
                full_scans: 0,
            });
        }
        let frame = self.frames.last_mut().expect("loop frame was pushed");
        let active = match &mut frame.iterations {
            Iterations::Repeat(remaining) => {
                if *remaining == 0 {
                    false
                } else {
                    *remaining -= 1;
                    true
                }
            }
            Iterations::ForEach {
                binding,
                items,
                next_index,
                taken,
                current_index,
            } => {
                if let Some(item) = items.get(*next_index) {
                    let index = *next_index;
                    *next_index += 1;
                    *taken += 1;
                    *current_index = Some(index);
                    bindings.insert(binding.clone(), item.clone());
                    true
                } else {
                    *current_index = None;
                    false
                }
            }
            Iterations::While => match kind {
                LoopKind::While { condition } => control::evaluate(condition, bindings)?,
                LoopKind::WhileCommand {
                    call,
                    expect_success,
                } => command(call, *expect_success, &*bindings)?,
                _ => bail!("loop frame kind mismatch"),
            },
        };
        if !active {
            let mut frame = self.frames.pop().expect("active loop frame");
            Self::remove_frame_locals(&mut frame, bindings);
            return Ok(false);
        }
        let entered = self.shared_entered.as_mut().unwrap_or(&mut frame.entered);
        if *entered >= self.limit {
            bail!("loop iteration budget of {} exceeded", self.limit);
        }
        *entered += 1;
        Ok(true)
    }
    /// The element index and item of the `for each` at `header` that is running now.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn current_element(&self, header: usize) -> Option<(usize, &Value)> {
        let frame = self
            .frames
            .iter()
            .rev()
            .find(|frame| frame.header == header)?;
        match &frame.iterations {
            Iterations::ForEach {
                items,
                taken,
                current_index: Some(index),
                ..
            } => items.get(*index).map(|item| (*taken - 1, item)),
            _ => None,
        }
    }

    /// Re-enter a top-level `for each` whose first `consumed` items already ran in a
    /// checkpointed run. The next header check yields item `consumed`.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn restore_for_each(
        &mut self,
        header: usize,
        binding: &str,
        outer: BTreeSet<String>,
        items: Vec<Value>,
        consumed: usize,
    ) -> Result<()> {
        if consumed > items.len() {
            bail!("checkpoint restored more for each elements than the list holds");
        }
        if self.frames.last().is_some() {
            bail!("checkpoint restored a for each inside another loop");
        }
        let restored_total = self
            .shared_entered
            .unwrap_or(0)
            .checked_add(consumed)
            .ok_or_else(|| anyhow!("loop iteration budget of {} exceeded", self.limit))?;
        if restored_total > self.limit {
            bail!("loop iteration budget of {} exceeded", self.limit);
        }
        if let Some(total) = &mut self.shared_entered {
            *total = restored_total;
        }
        self.frames.push(Frame {
            header,
            outer,
            locals: None,
            entered: consumed,
            iterations: Iterations::ForEach {
                binding: binding.to_owned(),
                items: std::sync::Arc::new(items),
                next_index: consumed,
                taken: consumed,
                current_index: None,
            },
            job_parent: 0,
            job_scope: None,
            #[cfg(test)]
            full_scans: 0,
        });
        Ok(())
    }

    /// Drop the bindings a loop body introduced while keeping outer updates.
    /// The first boundary learns the introduced names with one full scan;
    /// later boundaries remove only those names. Loop bodies only insert
    /// bindings (removals happen at temporary-scope ends, catch unwinds, and
    /// here), so matching lengths after targeted removal mean the sets match.
    /// Any leftover names mean a dynamic scope added new ones, so fall back
    /// to the full scan and merge the result into the cache. Restored frames
    /// learn the same way, keeping the previous full-scan behavior until
    /// equivalence holds.
    fn remove_frame_locals(frame: &mut Frame, bindings: &mut BTreeMap<String, Value>) {
        let Frame { outer, locals, .. } = frame;
        if let Some(locals) = locals.as_deref() {
            for name in locals {
                bindings.remove(name);
            }
            if bindings.len() == outer.len() {
                return;
            }
        }
        let mut learned = Vec::new();
        bindings.retain(|name, _| {
            let keep = outer.contains(name);
            if !keep {
                learned.push(name.clone());
            }
            keep
        });
        // Keep names learned earlier: a branch that defined them before can
        // define them again, and removing an absent name is a no-op.
        if let Some(previous) = std::mem::take(locals) {
            learned.extend(previous);
            learned.sort();
            learned.dedup();
        }
        #[cfg(test)]
        {
            frame.full_scans += 1;
        }
        *locals = Some(learned);
    }

    pub fn end_iteration(
        &mut self,
        header: usize,
        bindings: &mut BTreeMap<String, Value>,
    ) -> Result<Option<(usize, usize)>> {
        let frame = self
            .frames
            .last_mut()
            .context("loop end without active loop")?;
        if frame.header != header {
            bail!("loop end does not match active loop");
        }
        let scope = frame
            .job_scope
            .take()
            .map(|scope| (frame.job_parent, scope));
        Self::remove_frame_locals(frame, bindings);
        Ok(scope)
    }

    pub fn set_job_scope(&mut self, header: usize, parent: usize, scope: usize) -> Result<()> {
        let frame = self
            .frames
            .last_mut()
            .context("loop scope without active loop")?;
        if frame.header != header || frame.job_scope.is_some() {
            bail!("loop job scope does not match active iteration");
        }
        frame.job_parent = parent;
        frame.job_scope = Some(scope);
        Ok(())
    }

    pub fn job_scopes(&self) -> impl Iterator<Item = usize> + '_ {
        self.frames.iter().rev().filter_map(|frame| frame.job_scope)
    }

    /// Remove nested loop frames crossed by a lexical transfer. Each popped
    /// frame restores the names that existed before that loop was entered.
    pub fn unwind_to(
        &mut self,
        depth: usize,
        bindings: &mut BTreeMap<String, Value>,
    ) -> Result<Vec<(usize, usize)>> {
        if depth > self.frames.len() {
            bail!("control transfer targets an inactive loop scope");
        }
        let mut scopes = Vec::new();
        while self.frames.len() > depth {
            let mut frame = self.frames.pop().expect("loop depth checked");
            if let Some(scope) = frame.job_scope {
                scopes.push((frame.job_parent, scope));
            }
            Self::remove_frame_locals(&mut frame, bindings);
        }
        Ok(scopes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_literal_list_uses_uninhabited_item_type() {
        assert_eq!(
            element_type(&Value::List(Vec::new()), &BTreeMap::new()).unwrap(),
            InputType::Never
        );
        assert_eq!(
            element_type(
                &Value::Reference("items".into()),
                &BTreeMap::from([("items".into(), InputType::JsonList)]),
            )
            .unwrap(),
            InputType::Json,
            "a declared JSON list keeps its dynamic element type"
        );
        assert_eq!(
            element_type(
                &Value::Reference("item".into()),
                &BTreeMap::from([("item".into(), InputType::Never)]),
            )
            .unwrap(),
            InputType::Never,
            "nested loops over an uninhabited item are also uninhabited"
        );
    }

    #[test]
    fn validation_rejects_temporary_outer_type_drift_and_unknown_outer_writes() -> Result<()> {
        let registry = Registry::from_sources(&[] as &[&str])?;
        let program = crate::parser::parse(
            "accept flag as boolean\nrepeat 1 times\n  run \"true\" with arguments [] and keep status as flag\n",
        )?;
        assert!(format!(
            "{:#}",
            super::super::validate(&program, &registry).unwrap_err()
        )
        .contains("must remain boolean"));
        let unknown = crate::parser::parse(
            "repeat 1 times\n  run \"true\" with arguments [] and keep status as flag\n",
        )?;
        let error =
            validate_with_inputs(&unknown, &registry, BTreeSet::from(["flag".into()]), false)
                .unwrap_err();
        assert!(format!("{error:#}").contains("outer type is unknown"));
        // Reading unknown external values remains supported.
        let read =
            crate::parser::parse("repeat 1 times\n  run \"printf\" with arguments [flag]\n")?;
        validate_with_inputs(&read, &registry, BTreeSet::from(["flag".into()]), false)?;
        Ok(())
    }

    #[test]
    fn known_while_operands_are_checked_before_effects() {
        let kind = LoopKind::While {
            condition: crate::ast::Condition {
                left: Value::Reference("flag".into()),
                right: Value::Bool(true),
                negated: false,
                operator: crate::ast::ConditionOperator::Equals,
            },
        };
        assert!(preflight(
            &kind,
            &BTreeMap::from([("flag".into(), Value::String("true".into()))]),
            None,
        )
        .is_err());
        assert!(preflight(
            &kind,
            &BTreeMap::from([("flag".into(), Value::List(vec![]))]),
            None,
        )
        .is_err());
        assert!(preflight(
            &kind,
            &BTreeMap::from([("flag".into(), Value::Bool(false))]),
            None,
        )
        .is_ok());
        assert!(preflight(&kind, &BTreeMap::new(), None).is_ok());
    }

    #[test]
    fn list_snapshot_and_iteration_scope_preserve_outer_updates() -> Result<()> {
        let mut bindings = BTreeMap::from([
            (
                "items".into(),
                Value::List(vec![Value::String("a".into()), Value::String("b".into())]),
            ),
            ("outer".into(), Value::Integer(1)),
        ]);
        let kind = LoopKind::ForEach {
            binding: "item".into(),
            values: Value::Reference("items".into()),
        };
        let mut stack = LoopStack::default();
        assert!(stack.header(3, &kind, &mut bindings)?);
        assert_eq!(bindings["item"], Value::String("a".into()));
        bindings.insert("items".into(), Value::List(vec![]));
        bindings.insert("outer".into(), Value::Integer(2));
        bindings.insert("local".into(), Value::Bool(true));
        stack.end_iteration(3, &mut bindings)?;
        assert!(!bindings.contains_key("local"));
        assert!(!bindings.contains_key("item"));
        assert!(stack.header(3, &kind, &mut bindings)?);
        assert_eq!(bindings["item"], Value::String("b".into()));
        stack.end_iteration(3, &mut bindings)?;
        assert!(!stack.header(3, &kind, &mut bindings)?);
        assert_eq!(bindings["outer"], Value::Integer(2));
        assert!(!bindings.contains_key("item"));
        Ok(())
    }

    #[test]
    fn nested_loops_have_independent_limits() -> Result<()> {
        let one = LoopKind::Repeat {
            count: Value::Integer(1),
        };
        let mut stack = LoopStack::with_limit(1);
        let mut bindings = BTreeMap::new();
        assert!(stack.header(0, &one, &mut bindings)?);
        assert!(stack.header(2, &one, &mut bindings)?);
        stack.end_iteration(2, &mut bindings)?;
        assert!(!stack.header(2, &one, &mut bindings)?);
        stack.end_iteration(0, &mut bindings)?;
        assert!(!stack.header(0, &one, &mut bindings)?);
        assert!(stack.header(4, &one, &mut bindings)?);
        Ok(())
    }

    #[test]
    fn legacy_policy_shares_one_counter_across_nested_and_sequential_loops() -> Result<()> {
        let one = LoopKind::Repeat {
            count: Value::Integer(1),
        };
        let mut stack = LoopStack::with_policy(1, true);
        let mut bindings = BTreeMap::new();
        assert!(stack.header(0, &one, &mut bindings)?);
        assert!(stack
            .header(2, &one, &mut bindings)
            .unwrap_err()
            .to_string()
            .contains("budget of 1"));
        let mut sequential = LoopStack::with_policy(1, true);
        assert!(sequential.header(0, &one, &mut bindings)?);
        sequential.end_iteration(0, &mut bindings)?;
        assert!(!sequential.header(0, &one, &mut bindings)?);
        assert!(sequential
            .header(4, &one, &mut bindings)
            .unwrap_err()
            .to_string()
            .contains("budget of 1"));
        Ok(())
    }

    #[test]
    fn while_reevaluates_updated_outer_binding_and_zero_repeat_has_no_binding_changes() -> Result<()>
    {
        let mut bindings = BTreeMap::from([("ready".into(), Value::Bool(false))]);
        let kind = LoopKind::While {
            condition: crate::ast::Condition {
                left: Value::Reference("ready".into()),
                right: Value::Bool(false),
                negated: false,
                operator: crate::ast::ConditionOperator::Equals,
            },
        };
        let mut stack = LoopStack::default();
        assert!(stack.header(0, &kind, &mut bindings)?);
        bindings.insert("ready".into(), Value::Bool(true));
        stack.end_iteration(0, &mut bindings)?;
        assert!(!stack.header(0, &kind, &mut bindings)?);
        let before = bindings.clone();
        assert!(!stack.header(
            3,
            &LoopKind::Repeat {
                count: Value::Integer(0)
            },
            &mut bindings
        )?);
        assert_eq!(before, bindings);
        Ok(())
    }

    #[test]
    fn iteration_boundaries_drop_only_body_locals_without_rescanning() -> Result<()> {
        let mut bindings = BTreeMap::new();
        for index in 0..200 {
            bindings.insert(format!("outer{index:03}"), Value::Integer(index));
        }
        let kind = LoopKind::Repeat {
            count: Value::Integer(4),
        };
        let mut stack = LoopStack::default();
        for round in 0..4 {
            assert!(stack.header(0, &kind, &mut bindings)?);
            bindings.insert("outer005".into(), Value::Integer(1000 + round));
            bindings.insert("scratch".into(), Value::Bool(true));
            stack.end_iteration(0, &mut bindings)?;
            assert!(!bindings.contains_key("scratch"));
            assert_eq!(bindings["outer005"], Value::Integer(1000 + round));
            assert_eq!(bindings.len(), 200);
        }
        assert_eq!(stack.frames[0].full_scans, 1);
        assert!(!stack.header(0, &kind, &mut bindings)?);
        assert_eq!(bindings.len(), 200);
        assert_eq!(bindings["outer005"], Value::Integer(1003));
        Ok(())
    }

    #[test]
    fn unwind_to_restores_each_popped_frame() -> Result<()> {
        let mut bindings = BTreeMap::from([("outer".into(), Value::Integer(1))]);
        let kind = LoopKind::Repeat {
            count: Value::Integer(2),
        };
        let mut stack = LoopStack::default();
        assert!(stack.header(0, &kind, &mut bindings)?);
        bindings.insert("middle".into(), Value::Bool(true));
        assert!(stack.header(8, &kind, &mut bindings)?);
        bindings.insert("inner".into(), Value::Bool(false));
        bindings.insert("outer".into(), Value::Integer(2));
        stack.unwind_to(0, &mut bindings)?;
        assert_eq!(
            bindings,
            BTreeMap::from([("outer".into(), Value::Integer(2))])
        );
        Ok(())
    }

    #[test]
    fn genuinely_new_names_fall_back_to_a_full_scan() -> Result<()> {
        let mut bindings = BTreeMap::from([("outer".into(), Value::Integer(1))]);
        let kind = LoopKind::Repeat {
            count: Value::Integer(3),
        };
        let mut stack = LoopStack::default();
        assert!(stack.header(0, &kind, &mut bindings)?);
        bindings.insert("first".into(), Value::Bool(true));
        stack.end_iteration(0, &mut bindings)?;
        assert_eq!(stack.frames[0].full_scans, 1);
        assert!(stack.header(0, &kind, &mut bindings)?);
        bindings.insert("second".into(), Value::Bool(false));
        stack.end_iteration(0, &mut bindings)?;
        assert_eq!(
            bindings,
            BTreeMap::from([("outer".into(), Value::Integer(1))])
        );
        assert_eq!(stack.frames[0].full_scans, 2);
        assert!(stack.header(0, &kind, &mut bindings)?);
        stack.end_iteration(0, &mut bindings)?;
        assert_eq!(stack.frames[0].full_scans, 2);
        assert!(!stack.header(0, &kind, &mut bindings)?);
        Ok(())
    }

    #[test]
    fn break_through_nested_frames_keeps_outer_updates_after_cached_cleanup() -> Result<()> {
        let mut bindings = BTreeMap::from([
            (
                "items".into(),
                Value::List(vec![Value::String("a".into()), Value::String("b".into())]),
            ),
            ("outer".into(), Value::Integer(1)),
        ]);
        let each = LoopKind::ForEach {
            binding: "item".into(),
            values: Value::Reference("items".into()),
        };
        let repeat = LoopKind::Repeat {
            count: Value::Integer(2),
        };
        let mut stack = LoopStack::default();
        assert!(stack.header(0, &each, &mut bindings)?);
        assert!(stack.header(2, &repeat, &mut bindings)?);
        bindings.insert("inner".into(), Value::Bool(true));
        bindings.insert("outer".into(), Value::Integer(2));
        // Finishing the inner iteration teaches its frame the body name.
        stack.end_iteration(2, &mut bindings)?;
        assert!(stack.header(2, &repeat, &mut bindings)?);
        bindings.insert("inner".into(), Value::Bool(true));
        bindings.insert("outer".into(), Value::Integer(3));
        // A break leaves both loops at once, with the inner one still active.
        stack.unwind_to(0, &mut bindings)?;
        assert_eq!(
            bindings,
            BTreeMap::from([
                (
                    "items".into(),
                    Value::List(vec![Value::String("a".into()), Value::String("b".into())]),
                ),
                ("outer".into(), Value::Integer(3)),
            ])
        );
        Ok(())
    }

    #[test]
    fn continue_reuses_learned_names_and_keeps_outer_updates() -> Result<()> {
        let mut bindings = BTreeMap::from([("outer".into(), Value::Integer(0))]);
        let kind = LoopKind::Repeat {
            count: Value::Integer(3),
        };
        let mut stack = LoopStack::default();
        assert!(stack.header(0, &kind, &mut bindings)?);
        bindings.insert("scratch".into(), Value::Bool(true));
        bindings.insert("outer".into(), Value::Integer(1));
        // Continue ends the iteration straight away after the body's first write.
        stack.end_iteration(0, &mut bindings)?;
        for round in 2..=3 {
            assert!(stack.header(0, &kind, &mut bindings)?);
            // Later iterations skip the scratch write, so the cached names are
            // removed without a body local to find.
            bindings.insert("outer".into(), Value::Integer(round));
            stack.end_iteration(0, &mut bindings)?;
            assert!(!bindings.contains_key("scratch"));
            assert_eq!(bindings["outer"], Value::Integer(round));
        }
        assert_eq!(stack.frames[0].full_scans, 1);
        assert!(!stack.header(0, &kind, &mut bindings)?);
        assert_eq!(
            bindings,
            BTreeMap::from([("outer".into(), Value::Integer(3))])
        );
        Ok(())
    }

    #[test]
    fn iteration_binding_over_an_outer_name_keeps_its_diagnostic() {
        let mut bindings = BTreeMap::from([
            ("items".into(), Value::List(vec![Value::String("a".into())])),
            ("item".into(), Value::String("outer".into())),
        ]);
        let kind = LoopKind::ForEach {
            binding: "item".into(),
            values: Value::Reference("items".into()),
        };
        let mut stack = LoopStack::default();
        let error = stack.header(0, &kind, &mut bindings).unwrap_err();
        assert_eq!(
            format!("{error:#}"),
            "iteration binding \"item\" is already defined"
        );
        assert_eq!(bindings["item"], Value::String("outer".into()));
        assert!(stack.frames.is_empty());
    }

    #[test]
    fn restored_for_each_learns_names_then_uses_cached_cleanup() -> Result<()> {
        let items = vec![Value::Integer(10), Value::Integer(20), Value::Integer(30)];
        let mut bindings = BTreeMap::from([("outer".into(), Value::Integer(1))]);
        let kind = LoopKind::ForEach {
            binding: "item".into(),
            values: Value::List(vec![]),
        };
        let mut stack = LoopStack::default();
        stack.restore_for_each(0, "item", BTreeSet::from(["outer".into()]), items, 1)?;
        assert!(stack.header(0, &kind, &mut bindings)?);
        assert_eq!(bindings["item"], Value::Integer(20));
        bindings.insert("outer".into(), Value::Integer(2));
        bindings.insert("scratch".into(), Value::Bool(true));
        // The restored frame has no cache yet, so its first boundary scans.
        stack.end_iteration(0, &mut bindings)?;
        assert_eq!(stack.frames[0].full_scans, 1);
        assert_eq!(
            bindings,
            BTreeMap::from([("outer".into(), Value::Integer(2))])
        );
        assert!(stack.header(0, &kind, &mut bindings)?);
        assert_eq!(bindings["item"], Value::Integer(30));
        bindings.insert("outer".into(), Value::Integer(3));
        stack.end_iteration(0, &mut bindings)?;
        assert_eq!(stack.frames[0].full_scans, 1);
        assert!(!stack.header(0, &kind, &mut bindings)?);
        assert_eq!(
            bindings,
            BTreeMap::from([("outer".into(), Value::Integer(3))])
        );
        Ok(())
    }

    #[test]
    fn for_each_current_element_tracks_shared_snapshot_without_duplication() -> Result<()> {
        let large_a = Value::String("a".repeat(64 * 1024));
        let large_b = Value::String("b".repeat(64 * 1024));
        let mut bindings = BTreeMap::from([(
            "items".into(),
            Value::List(vec![large_a.clone(), large_b.clone()]),
        )]);
        let kind = LoopKind::ForEach {
            binding: "item".into(),
            values: Value::Reference("items".into()),
        };
        let mut stack = LoopStack::default();
        assert!(stack.header(5, &kind, &mut bindings)?);
        assert_eq!(stack.current_element(5), Some((0, &large_a)));
        assert_eq!(bindings["item"], large_a);
        let first_ptr = match &stack.frames[0].iterations {
            Iterations::ForEach { items, .. } => std::sync::Arc::as_ptr(items),
            _ => unreachable!("expected ForEach frame"),
        };
        stack.end_iteration(5, &mut bindings)?;
        assert!(stack.header(5, &kind, &mut bindings)?);
        assert_eq!(stack.current_element(5), Some((1, &large_b)));
        assert_eq!(bindings["item"], large_b);
        let second_ptr = match &stack.frames[0].iterations {
            Iterations::ForEach { items, .. } => std::sync::Arc::as_ptr(items),
            _ => unreachable!("expected ForEach frame"),
        };
        assert_eq!(first_ptr, second_ptr);
        stack.end_iteration(5, &mut bindings)?;
        assert!(!stack.header(5, &kind, &mut bindings)?);
        assert_eq!(stack.current_element(5), None);
        Ok(())
    }

    #[test]
    fn restored_for_each_current_element_keeps_absolute_indices() -> Result<()> {
        let items = vec![Value::Integer(10), Value::Integer(20), Value::Integer(30)];
        let mut bindings = BTreeMap::new();
        let kind = LoopKind::ForEach {
            binding: "item".into(),
            values: Value::List(vec![]),
        };
        let mut stack = LoopStack::default();
        stack.restore_for_each(2, "item", BTreeSet::new(), items, 1)?;
        assert_eq!(stack.current_element(2), None);
        assert!(stack.header(2, &kind, &mut bindings)?);
        assert_eq!(stack.current_element(2), Some((1, &Value::Integer(20))));
        stack.end_iteration(2, &mut bindings)?;
        assert!(stack.header(2, &kind, &mut bindings)?);
        assert_eq!(stack.current_element(2), Some((2, &Value::Integer(30))));
        stack.end_iteration(2, &mut bindings)?;
        assert!(!stack.header(2, &kind, &mut bindings)?);
        Ok(())
    }

    #[test]
    fn preflight_checks_borrowed_references_without_cloning_payloads() {
        let list_kind = LoopKind::ForEach {
            binding: "item".into(),
            values: Value::Reference("items".into()),
        };
        let bindings = BTreeMap::from([
            (
                "items".into(),
                Value::List(vec![Value::String("x".repeat(64 * 1024))]),
            ),
            ("not_list".into(), Value::String("y".repeat(64 * 1024))),
            ("count".into(), Value::Integer(3)),
        ]);
        assert!(preflight(&list_kind, &bindings, Some(10)).is_ok());
        let bad_list_kind = LoopKind::ForEach {
            binding: "item".into(),
            values: Value::Reference("not_list".into()),
        };
        assert!(preflight(&bad_list_kind, &bindings, Some(10)).is_err());
        let repeat_kind = LoopKind::Repeat {
            count: Value::Reference("count".into()),
        };
        assert!(preflight(&repeat_kind, &bindings, Some(10)).is_ok());
        assert!(preflight(&repeat_kind, &bindings, Some(2)).is_err());
    }
}
