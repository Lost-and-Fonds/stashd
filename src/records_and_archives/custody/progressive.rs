use std::collections::BTreeMap;

use laravel::Result;
use serde::{Deserialize, Serialize};

use super::{Accepted, Component, Continuation, FailureKind, Receipt, ScopeId, failure, text};
use crate::records_and_archives::Pin;

pub(crate) const MAX_CHANGES: usize = 64;
const MAX_ENTRIES: usize = 1024;
const MAX_UPDATE_BYTES: usize = 8192;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Intent {
    New,
    Resume,
    RetryMissing,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Facet {
    pub(crate) schema: String,
    pub(crate) json: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Diagnostic {
    pub(crate) message: String,
    pub(crate) evidence: Vec<Facet>,
}

impl Diagnostic {
    fn validate(&self) -> Result<()> {
        validate_facets(&self.evidence)
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Disposition {
    Retryable,
    Terminal,
    Unknown,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Deficiency {
    pub(crate) disposition: Disposition,
    pub(crate) diagnostic: Diagnostic,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Coverage {
    Complete,
    Partial(Vec<Deficiency>),
    Indeterminate(Diagnostic),
}

impl Coverage {
    fn validate(&self) -> Result<()> {
        match self {
            Self::Complete => Ok(()),
            Self::Partial(gaps) if gaps.is_empty() => Err(failure(
                FailureKind::Invalid,
                "Partial coverage requires a deficiency",
            )),
            Self::Partial(gaps) => gaps.iter().try_for_each(|gap| gap.diagnostic.validate()),
            Self::Indeterminate(diagnostic) => diagnostic.validate(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Compatibility {
    Compatible(Diagnostic),
    Changed(Diagnostic),
    Unverifiable(Diagnostic),
}

impl Compatibility {
    pub(super) fn validate(&self) -> Result<()> {
        bounded(self)?;
        match self {
            Self::Compatible(diagnostic)
            | Self::Changed(diagnostic)
            | Self::Unverifiable(diagnostic) => diagnostic.validate(),
        }
    }

    pub(super) fn compatible(&self) -> bool {
        matches!(self, Self::Compatible(_))
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum ExpectedSize {
    Exact(u64),
    Estimated(u64),
    Unknown(Diagnostic),
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AssetExpectation {
    pub asset: String,
    pub size: ExpectedSize,
}

impl AssetExpectation {
    fn validate(&self) -> Result<()> {
        super::semantic_key(&self.asset)?;
        if let ExpectedSize::Unknown(diagnostic) = &self.size {
            text(&diagnostic.message, MAX_UPDATE_BYTES)?;
            diagnostic.validate()?;
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ComponentExpectation {
    pub key: Component,
    pub exact_bytes: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AssetSeal {
    pub(crate) asset: String,
    pub(crate) coverage: Coverage,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Change {
    DeclareAsset(AssetExpectation),
    DeclareComponent(ComponentExpectation),
    ReviseSize(AssetExpectation),
    SealAsset(AssetSeal),
    SealScope(Coverage),
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Update {
    pub base_revision: u64,
    pub capture_basis: Option<String>,
    pub changes: Vec<Change>,
    pub continuation: Continuation,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DiscoveryObservation {
    pub basis: String,
    pub changes: Vec<Change>,
}

impl DiscoveryObservation {
    pub(crate) fn seals_scope(&self) -> bool {
        self.changes
            .iter()
            .any(|change| matches!(change, Change::SealScope(_)))
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RetryPlan {
    pub parent: ScopeId,
    pub item: Pin,
    basis: String,
    gaps: Vec<ComponentExpectation>,
    pub enumerated: bool,
    pub exact_totals: BTreeMap<String, u64>,
}

impl DiscoveryObservation {
    pub(crate) fn validate_stream<'a>(
        observations: impl IntoIterator<Item = &'a Self>,
    ) -> Result<()> {
        let mut state = Progressive::default();
        for observation in observations {
            state.observe(observation)?;
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Position {
    pub revision: u64,
    pub capture_basis: Option<String>,
    pub continuation: Option<String>,
    pub coverage: Option<Coverage>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Terminal {
    pub revision: u64,
    pub outcome: Coverage,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Descriptor {
    pub reference: String,
    pub media_type: Option<String>,
    pub size_bytes: u64,
    pub metadata: Vec<Facet>,
}

impl Descriptor {
    pub(super) fn validate(&self) -> Result<()> {
        if serde_json::to_vec(self)?.len() > 2048 {
            return Err(failure(
                FailureKind::LimitExceeded,
                "Staged descriptor exceeds bound",
            ));
        }
        text(&self.reference, 512)?;
        validate_facets(&self.metadata)
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Stamp {
    pub revision: u64,
    pub watermark: u64,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case", tag = "kind", deny_unknown_fields)]
pub(crate) enum Entry {
    Asset {
        state: AssetState,
    },
    Component {
        expectation: ComponentExpectation,
        receipt: Option<Receipt>,
    },
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Page {
    pub stamp: Stamp,
    pub position: Position,
    pub entry: Option<Entry>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AssetState {
    pub expectation: AssetExpectation,
    pub coverage: Option<Coverage>,
}

#[derive(Default)]
pub(super) struct Progressive {
    pub position: Position,
    pub terminal: Option<Terminal>,
    pub confirmation: Option<Compatibility>,
    expectations: Expectations,
    updates: BTreeMap<u64, (Update, Position)>,
    discovery: Vec<DiscoveryObservation>,
    discovery_bound: bool,
    pub discovery_closed: bool,
    pub retry: Option<RetryPlan>,
    pub retry_compatible: bool,
}

#[derive(Clone, Default)]
struct Expectations {
    assets: BTreeMap<String, Asset>,
    components: BTreeMap<Component, ComponentExpectation>,
}

#[derive(Clone)]
struct Asset {
    declared: ExpectedSize,
    state: AssetState,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum UpdateOrigin {
    Acquisition,
    Journal,
    Discovery,
}

impl Progressive {
    pub(super) fn retry_plan(
        &self,
        parent: ScopeId,
        item: Pin,
        accepted: &BTreeMap<Component, Accepted>,
    ) -> Result<RetryPlan> {
        if !matches!(
            self.terminal.as_ref().map(|terminal| &terminal.outcome),
            Some(Coverage::Partial(_))
        ) {
            return Err(conflict("Retry Missing requires settled partial coverage"));
        }
        let basis = self
            .position
            .capture_basis
            .clone()
            .ok_or_else(|| conflict("Retry Missing requires a saved capture basis"))?;
        let gaps: Vec<_> = self
            .expectations
            .components
            .values()
            .filter(|entry| !accepted.contains_key(&entry.key))
            .cloned()
            .collect();
        if gaps.is_empty() {
            return Err(conflict("No declared component gap to retry"));
        }
        let enumerated = self.retry.as_ref().map_or_else(
            || {
                self.position.coverage == Some(Coverage::Complete)
                    && self
                        .expectations
                        .assets
                        .values()
                        .all(|asset| asset.state.coverage == Some(Coverage::Complete))
            },
            |prior| prior.enumerated,
        );
        let exact_totals = self.retry.as_ref().map_or_else(
            || {
                self.expectations
                    .assets
                    .iter()
                    .filter_map(|(key, asset)| {
                        if let ExpectedSize::Exact(bytes) = asset.state.expectation.size {
                            Some((key.clone(), bytes))
                        } else {
                            None
                        }
                    })
                    .collect()
            },
            |prior| prior.exact_totals.clone(),
        );
        Ok(RetryPlan {
            parent,
            item,
            basis,
            gaps,
            enumerated,
            exact_totals,
        })
    }

    pub(super) fn seed_retry(&mut self, plan: &RetryPlan) -> Result<()> {
        if self.retry.is_some() || self.position.revision != 0 || plan.gaps.is_empty() {
            return Err(conflict("Retry Missing scope already has expectations"));
        }
        if serde_json::to_vec(plan)?.len() > 48 * 1024 {
            return Err(failure(
                FailureKind::LimitExceeded,
                "Retry Missing selection exceeds the journal limit",
            ));
        }
        text(&plan.basis, 2048)?;
        let mut expectations = Expectations::default();
        for gap in &plan.gaps {
            gap.key.validate()?;
            expectations
                .assets
                .entry(gap.key.asset.clone())
                .or_insert_with(|| {
                    let size = ExpectedSize::Unknown(Diagnostic {
                        message: "Retry Missing covers only the declared gaps".into(),
                        evidence: Vec::new(),
                    });
                    Asset {
                        declared: size.clone(),
                        state: AssetState {
                            expectation: AssetExpectation {
                                asset: gap.key.asset.clone(),
                                size,
                            },
                            coverage: None,
                        },
                    }
                });
            if expectations
                .components
                .insert(gap.key.clone(), gap.clone())
                .is_some()
            {
                return Err(conflict("Retry Missing repeats a component slot"));
            }
        }
        self.expectations = expectations;
        self.position.capture_basis = Some(plan.basis.clone());
        self.retry = Some(plan.clone());
        Ok(())
    }

    pub(super) fn check_mutation(&self, needs_confirmation: bool) -> Result<()> {
        if needs_confirmation {
            return match &self.confirmation {
                Some(confirmation) if confirmation.compatible() => Ok(()),
                Some(_) => Err(failure(
                    FailureKind::SourceIncompatible,
                    "Source compatibility was refused",
                )),
                None => Err(failure(
                    FailureKind::ResumeRequired,
                    "Acquisition requires source compatibility confirmation",
                )),
            };
        }
        Ok(())
    }

    pub(super) fn replay(&self, update: &Update) -> Result<Option<&Position>> {
        match self.updates.get(&update.base_revision) {
            Some((prior, position)) if prior == update => Ok(Some(position)),
            None if update.base_revision == self.position.revision => Ok(None),
            _ => Err(conflict("Expectation revision differs")),
        }
    }

    pub(super) fn update(&mut self, update: &Update, recovering: bool) -> Result<()> {
        let origin = if recovering {
            UpdateOrigin::Journal
        } else {
            UpdateOrigin::Acquisition
        };
        self.apply_update(update, origin)?;
        // Preserve the publication evidence recorded by older basis-echo journals.
        self.retry_compatible |=
            recovering && self.retry.is_some() && update.capture_basis.is_some();
        Ok(())
    }

    fn apply_update(&mut self, update: &Update, origin: UpdateOrigin) -> Result<()> {
        bounded(update)?;
        if self.replay(update)?.is_some() {
            return Err(conflict("Duplicate expectation decision in journal"));
        }
        if update.changes.len() > MAX_CHANGES {
            return Err(failure(
                FailureKind::LimitExceeded,
                "Too many expectation changes",
            ));
        }
        if update.changes.is_empty()
            && update.capture_basis.is_none()
            && update.continuation == Continuation::Keep
        {
            return Err(failure(FailureKind::Invalid, "Empty expectation update"));
        }
        update.continuation.validate()?;
        let mut position = self.position.clone();
        if let Some(basis) = &update.capture_basis {
            text(basis, 2048)?;
            if position
                .capture_basis
                .as_ref()
                .is_some_and(|prior| prior != basis)
            {
                return Err(conflict("Capture basis differs"));
            }
            position.capture_basis = Some(basis.clone());
        }
        let discovery_open = self.discovery_bound && !self.discovery_closed;
        // Recovery must honour Asset seals already committed by older authorities.
        let block_asset_seal = origin == UpdateOrigin::Acquisition && discovery_open;
        let mut expectations = self.expectations.clone();
        for change in &update.changes {
            if self.retry.is_some()
                && match change {
                    Change::DeclareAsset(expectation) => {
                        !expectations.assets.contains_key(&expectation.asset)
                    }
                    Change::DeclareComponent(expectation) => {
                        !expectations.components.contains_key(&expectation.key)
                    }
                    _ => false,
                }
            {
                return Err(not_declared());
            }
            if origin != UpdateOrigin::Discovery
                && discovery_open
                && matches!(change, Change::SealScope(_))
                && position.coverage.is_none()
            {
                return Err(conflict("Discovery contribution is still open"));
            }
            expectations.apply(&mut position, change, block_asset_seal)?;
        }
        if expectations.assets.len() + expectations.components.len() > MAX_ENTRIES {
            return Err(failure(
                FailureKind::LimitExceeded,
                "Too many acquisition entries",
            ));
        }
        position.revision = position
            .revision
            .checked_add(1)
            .ok_or_else(|| failure(FailureKind::LimitExceeded, "Expectation revision exhausted"))?;
        update.continuation.apply(&mut position.continuation);
        if origin != UpdateOrigin::Discovery {
            self.updates
                .insert(update.base_revision, (update.clone(), position.clone()));
        }
        self.position = position;
        self.expectations = expectations;
        Ok(())
    }

    pub(super) fn check_import(
        &self,
        index: usize,
        observation: Option<&DiscoveryObservation>,
        closed: bool,
    ) -> Result<bool> {
        match observation {
            Some(value) if self.discovery.get(index) == Some(value) => Ok(false),
            Some(_) if index == self.discovery.len() && !self.discovery_closed && !closed => {
                Ok(true)
            }
            None if !closed && index == 0 => Ok(!self.discovery_bound),
            None if closed && index == self.discovery.len() => Ok(!self.discovery_closed),
            _ => Err(conflict("Discovery observation prefix differs")),
        }
    }

    pub(super) fn import(
        &mut self,
        index: usize,
        observation: Option<&DiscoveryObservation>,
        closed: bool,
    ) -> Result<()> {
        if !self.check_import(index, observation, closed)? {
            return Err(conflict("Duplicate imported Discovery decision"));
        }
        if let Some(observation) = observation {
            self.observe(observation)?;
        } else if closed {
            self.discovery_closed = true;
        }
        self.discovery_bound = true;
        Ok(())
    }

    fn observe(&mut self, observation: &DiscoveryObservation) -> Result<()> {
        if self.discovery_closed || observation.changes.is_empty() || self.discovery.len() >= 1024 {
            return Err(conflict(
                "Discovery observation stream is closed or exceeds its limit",
            ));
        }
        let close = observation.seals_scope();
        self.apply_update(
            &Update {
                base_revision: self.position.revision,
                capture_basis: Some(observation.basis.clone()),
                changes: observation.changes.clone(),
                continuation: Continuation::Keep,
            },
            UpdateOrigin::Discovery,
        )?;
        self.discovery.push(observation.clone());
        self.discovery_closed = close;
        Ok(())
    }

    pub(super) fn entry(
        &self,
        offset: usize,
        accepted: &BTreeMap<Component, Accepted>,
    ) -> Option<Entry> {
        if offset < self.expectations.assets.len() {
            return self
                .expectations
                .assets
                .values()
                .nth(offset)
                .map(|asset| Entry::Asset {
                    state: asset.state.clone(),
                });
        }
        self.expectations
            .components
            .iter()
            .nth(offset - self.expectations.assets.len())
            .map(|(key, expectation)| Entry::Component {
                expectation: expectation.clone(),
                receipt: accepted.get(key).map(|saved| saved.receipt.clone()),
            })
    }

    pub(super) fn component(&self, key: &Component) -> Result<&ComponentExpectation> {
        self.expectations
            .components
            .get(key)
            .ok_or_else(not_declared)
    }

    pub(super) fn check_size(&self, key: &Component, size: u64) -> Result<()> {
        if self
            .component(key)?
            .exact_bytes
            .is_some_and(|exact| exact != size)
        {
            return Err(conflict(
                "Finished component differs from exact expected length",
            ));
        }
        Ok(())
    }

    pub(super) fn validate_terminal(
        &self,
        terminal: &Terminal,
        mut accepted_size: impl FnMut(&Component) -> Option<u64>,
    ) -> Result<()> {
        bounded(terminal)?;
        if self.retry.is_some() && !self.retry_compatible {
            return Err(conflict(
                "Retry Missing has not affirmed the saved capture basis",
            ));
        }
        terminal.outcome.validate()?;
        let seal = self
            .position
            .coverage
            .as_ref()
            .ok_or_else(|| conflict("Scope is open"))?;
        if terminal.revision != self.position.revision {
            return Err(conflict("Terminal expectation revision differs"));
        }
        let mut totals = BTreeMap::<&str, u128>::new();
        let mut known_gap = matches!(seal, Coverage::Partial(_));
        let mut enumerated = matches!(seal, Coverage::Complete);
        for key in self.expectations.components.keys() {
            match accepted_size(key) {
                Some(size) => *totals.entry(&key.asset).or_default() += u128::from(size),
                None => known_gap = true,
            }
        }
        for (key, asset) in &self.expectations.assets {
            known_gap |= matches!(asset.state.coverage, Some(Coverage::Partial(_)));
            enumerated &= matches!(asset.state.coverage, Some(Coverage::Complete));
            if let ExpectedSize::Exact(exact) = asset.state.expectation.size {
                known_gap |= totals.get(key.as_str()).copied().unwrap_or(0) != u128::from(exact);
            }
        }
        if !matches!(
            (&terminal.outcome, known_gap, enumerated),
            (Coverage::Complete, false, true)
                | (Coverage::Partial(_), true, _)
                | (Coverage::Indeterminate(_), false, false)
        ) {
            return Err(conflict("Terminal outcome contradicts accepted coverage"));
        }
        Ok(())
    }
}

impl Expectations {
    fn apply(
        &mut self,
        position: &mut Position,
        change: &Change,
        block_asset_seal: bool,
    ) -> Result<()> {
        match change {
            Change::DeclareAsset(expectation) => {
                expectation.validate()?;
                if let Some(asset) = self.assets.get(&expectation.asset) {
                    return if asset.declared == expectation.size {
                        Ok(())
                    } else {
                        Err(conflict("Asset declaration differs"))
                    };
                }
                require_open(&position.coverage)?;
                self.assets.insert(
                    expectation.asset.clone(),
                    Asset {
                        declared: expectation.size.clone(),
                        state: AssetState {
                            expectation: expectation.clone(),
                            coverage: None,
                        },
                    },
                );
            }
            Change::DeclareComponent(expectation) => {
                expectation.key.validate()?;
                if let Some(prior) = self.components.get(&expectation.key) {
                    return if prior == expectation {
                        Ok(())
                    } else {
                        Err(conflict("Component declaration differs"))
                    };
                }
                require_open(&position.coverage)?;
                let asset = self
                    .assets
                    .get(&expectation.key.asset)
                    .ok_or_else(not_declared)?;
                require_open(&asset.state.coverage)?;
                self.components
                    .insert(expectation.key.clone(), expectation.clone());
            }
            Change::ReviseSize(expectation) => {
                expectation.validate()?;
                let asset = self
                    .assets
                    .get_mut(&expectation.asset)
                    .ok_or_else(not_declared)?;
                if asset.state.expectation == *expectation {
                    return Ok(());
                }
                require_open(&position.coverage)?;
                require_open(&asset.state.coverage)?;
                if matches!(asset.state.expectation.size, ExpectedSize::Exact(_)) {
                    return Err(conflict("Exact Asset size cannot change"));
                }
                asset.state.expectation = expectation.clone();
            }
            Change::SealAsset(seal) => {
                super::semantic_key(&seal.asset)?;
                let asset = self.assets.get_mut(&seal.asset).ok_or_else(not_declared)?;
                let was_open = asset.state.coverage.is_none();
                record_seal(&mut asset.state.coverage, &seal.coverage)?;
                if block_asset_seal && was_open {
                    return Err(conflict("Discovery contribution is still open"));
                }
            }
            Change::SealScope(coverage) => {
                if self
                    .assets
                    .values()
                    .any(|asset| asset.state.coverage.is_none())
                {
                    return Err(conflict("An Asset constituent set is open"));
                }
                record_seal(&mut position.coverage, coverage)?;
            }
        }
        Ok(())
    }
}

fn record_seal(saved: &mut Option<Coverage>, coverage: &Coverage) -> Result<()> {
    coverage.validate()?;
    if saved.as_ref() != Some(coverage) {
        require_open(saved)?;
        *saved = Some(coverage.clone());
    }
    Ok(())
}

fn require_open(coverage: &Option<Coverage>) -> Result<()> {
    if coverage.is_some() {
        return Err(failure(FailureKind::Settled, "Expectation set is sealed"));
    }
    Ok(())
}

fn bounded(value: &impl Serialize) -> Result<()> {
    if serde_json::to_vec(value)?.len() > MAX_UPDATE_BYTES {
        return Err(failure(
            FailureKind::LimitExceeded,
            "Acquisition value exceeds record bound",
        ));
    }
    Ok(())
}

fn validate_facets(evidence: &[Facet]) -> Result<()> {
    for facet in evidence {
        if facet.schema.is_empty() || !crate::json::decode(facet.json.as_bytes())?.is_object() {
            return Err(failure(
                FailureKind::Invalid,
                "Invalid acquisition metadata",
            ));
        }
    }
    Ok(())
}

fn conflict(detail: &str) -> laravel::Error {
    failure(FailureKind::Conflict, detail)
}

fn not_declared() -> laravel::Error {
    failure(
        FailureKind::NotDeclared,
        "Acquisition expectation is not declared",
    )
}
