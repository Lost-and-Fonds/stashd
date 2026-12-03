use std::collections::BTreeMap;

use laravel::Result;
use serde::{Deserialize, Serialize};

use super::{Accepted, Component, Continuation, FailureKind, Receipt, failure, text};

pub(crate) const MAX_CHANGES: usize = 64;
const MAX_ENTRIES: usize = 1024;
const MAX_UPDATE_BYTES: usize = 8192;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Intent {
    New,
    Resume,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Facet {
    schema: String,
    json: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Diagnostic {
    message: String,
    evidence: Vec<Facet>,
}

impl Diagnostic {
    fn validate(&self) -> Result<()> {
        validate_facets(&self.evidence)
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
enum Disposition {
    Retryable,
    Terminal,
    Unknown,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Deficiency {
    disposition: Disposition,
    diagnostic: Diagnostic,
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
    asset: String,
    coverage: Coverage,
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

impl Progressive {
    pub(super) fn check_mutation(&self, resume: bool) -> Result<()> {
        if resume {
            return match &self.confirmation {
                Some(confirmation) if confirmation.compatible() => Ok(()),
                Some(_) => Err(failure(
                    FailureKind::SourceIncompatible,
                    "Source compatibility was refused",
                )),
                None => Err(failure(
                    FailureKind::ResumeRequired,
                    "Resume requires source confirmation",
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

    pub(super) fn update(&mut self, update: &Update) -> Result<()> {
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
        let mut expectations = self.expectations.clone();
        for change in &update.changes {
            expectations.apply(&mut position, change)?;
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
        self.updates
            .insert(update.base_revision, (update.clone(), position.clone()));
        self.position = position;
        self.expectations = expectations;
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
    fn apply(&mut self, position: &mut Position, change: &Change) -> Result<()> {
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
                record_seal(&mut asset.state.coverage, &seal.coverage)?;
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
