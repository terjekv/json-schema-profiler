use std::{
    convert::Infallible,
    error::Error,
    fmt,
    panic::{AssertUnwindSafe, catch_unwind},
};

use jsonschema::{PatternOptions, Retrieve, Uri, Validator, error::ValidationErrorKind};
use serde::Serialize;
use serde_json::Value;

use crate::{
    DocumentId, ProfileError, SchemaCandidate, ValueLimit, ValueLimits, bounded::json_size,
    schema_guard,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FormatPolicy {
    #[default]
    Annotate,
    Assert,
}

/// Compilation options. Formats are annotations by default; schema admission is
/// limited to 10,000 nodes, depth 64, and 1 MB of compact JSON.
#[derive(Clone, Debug)]
pub struct SchemaOptions {
    formats: FormatPolicy,
    limits: ValueLimits,
}

impl Default for SchemaOptions {
    fn default() -> Self {
        Self {
            formats: FormatPolicy::Annotate,
            limits: ValueLimits::schema_default(),
        }
    }
}
impl SchemaOptions {
    pub fn with_formats(mut self, formats: FormatPolicy) -> Self {
        self.formats = formats;
        self
    }
    pub fn with_limits(mut self, limits: ValueLimits) -> Self {
        self.limits = limits;
        self
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SchemaError {
    InvalidSchema,
    UnsupportedDraft,
    UnsupportedKeyword { path: String },
    UnsupportedVocabulary,
    InvalidReference { path: String },
    RecursiveReference,
    LimitExceeded(ValueLimit),
    Compilation { keyword: String, path: String },
}
impl fmt::Display for SchemaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "schema compilation failed: {self:?}")
    }
}
impl Error for SchemaError {}

struct DenyRetrieval;
impl Retrieve for DenyRetrieval {
    fn retrieve(&self, _: &Uri<String>) -> Result<Value, Box<dyn Error + Send + Sync>> {
        Err("external schema retrieval is disabled".into())
    }
}

/// Validated, compiled, self-contained Draft 2020-12 schema. No network/file retrieval.
pub struct CompiledSchema {
    schema: Value,
    validator: Validator,
    formats: FormatPolicy,
}

impl CompiledSchema {
    /// Compiles a caller-supplied schema using the supported Draft 2020-12 subset.
    /// The compiled value owns a schema copy, including any literal annotations,
    /// `const`, and `enum` values. External retrieval is always disabled.
    ///
    /// # Errors
    ///
    /// Returns [`SchemaError`] for malformed schemas, unsupported drafts,
    /// vocabularies, formats or references, exceeded limits, or compilation failure.
    /// A successful compilation says nothing about acceptance of a document.
    ///
    /// ```rust
    /// use json_schema_profiler::{CompiledSchema, Document, EvaluationOptions, SchemaOptions};
    /// use serde_json::json;
    /// let compiled = CompiledSchema::new(&json!({"type": "integer"}), SchemaOptions::default())?;
    /// let value = json!("not an integer");
    /// assert!(compiled.verify([Document::new(&value)], EvaluationOptions::default()).is_err());
    /// assert!(CompiledSchema::new(&json!({"type": "unknown"}), SchemaOptions::default()).is_err());
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn new(schema: &Value, options: SchemaOptions) -> Result<Self, SchemaError> {
        options
            .limits
            .check(schema)
            .map_err(SchemaError::LimitExceeded)?;
        schema_guard::check(schema, options.formats)?;
        let validator = jsonschema::draft202012::options()
            .with_retriever(DenyRetrieval)
            .should_validate_formats(options.formats == FormatPolicy::Assert)
            .should_ignore_unknown_formats(false)
            .with_pattern_options(
                PatternOptions::regex()
                    .size_limit(1_000_000)
                    .dfa_size_limit(1_000_000),
            )
            .build(schema)
            .map_err(|error| SchemaError::Compilation {
                keyword: error.kind().keyword().to_owned(),
                path: error.schema_path().to_string(),
            })?;
        Ok(Self {
            schema: schema.clone(),
            validator,
            formats: options.formats,
        })
    }
    pub fn schema(&self) -> &Value {
        &self.schema
    }
    pub fn format_policy(&self) -> FormatPolicy {
        self.formats
    }

    /// Counts input records, including repeated IDs, and never retains instance values.
    /// Diagnostic truncation is independent of corpus completion.
    /// Use [`Self::try_evaluate`] when obtaining input records can fail.
    pub fn evaluate<'a>(
        &self,
        documents: impl IntoIterator<Item = Document<'a>>,
        options: EvaluationOptions,
    ) -> Evaluation {
        match self.try_evaluate(documents.into_iter().map(Ok::<_, Infallible>), options) {
            Ok(evaluation) => evaluation,
            Err(error) => match error.input_error {},
        }
    }

    /// Evaluates a replay whose input source can fail.
    ///
    /// Stops at the first input error without counting it or polling further records.
    /// The report retains only its zero-based index; the original error is returned
    /// separately in [`ReplayError`]. Input errors take precedence over the document
    /// limit when encountered in the single lookahead used to establish completion.
    /// `Ok` means no input error was encountered, not that evaluation was complete
    /// or every document was valid. Inspect [`Evaluation::status`] and coverage.
    ///
    /// # Errors
    ///
    /// Returns [`ReplayError`] with an incomplete report and the original caller
    /// error. Do not filter errors out of the iterator or turn them into exhaustion.
    ///
    /// ```rust
    /// use json_schema_profiler::{CompiledSchema, Document, EvaluationOptions,
    ///     EvaluationStatus, EvaluationStop, SchemaOptions};
    /// use serde_json::json;
    ///
    /// let schema = CompiledSchema::new(&json!({"type": "integer"}), SchemaOptions::default())?;
    /// let value = json!(1);
    /// let replay = [Ok(Document::new(&value)), Err("source unavailable")];
    /// let error = schema.try_evaluate(replay, EvaluationOptions::default()).unwrap_err();
    /// assert_eq!(error.input_error(), &"source unavailable");
    /// assert_eq!(error.evaluation().valid(), 1);
    /// assert_eq!(error.evaluation().status(), &EvaluationStatus::Incomplete(
    ///     EvaluationStop::InputError { document_index: 1 }
    /// ));
    /// assert!(!error.evaluation().all_valid());
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn try_evaluate<'a, E>(
        &self,
        documents: impl IntoIterator<Item = Result<Document<'a>, E>>,
        options: EvaluationOptions,
    ) -> Result<Evaluation, ReplayError<E>> {
        self.try_evaluate_records(documents, options)
    }

    /// Evaluates documents owned by the iterator, dropping each after evaluation.
    /// Parsing, source buffering and snapshot consistency remain caller-owned.
    pub fn evaluate_owned(
        &self,
        documents: impl IntoIterator<Item = OwnedDocument>,
        options: EvaluationOptions,
    ) -> Evaluation {
        match self.try_evaluate_owned(documents.into_iter().map(Ok::<_, Infallible>), options) {
            Ok(evaluation) => evaluation,
            Err(error) => match error.input_error {},
        }
    }

    /// Evaluates records parsed on demand, retaining at most the current input record.
    /// Coverage, limits, lookahead and error semantics match [`Self::try_evaluate`].
    ///
    /// # Errors
    /// Returns the first source error with its incomplete coverage report.
    ///
    /// ```rust
    /// use json_schema_profiler::{CompiledSchema, EvaluationOptions, OwnedDocument, SchemaOptions};
    /// use serde_json::{Value, json};
    /// let schema = CompiledSchema::new(&json!({"type": "integer"}), SchemaOptions::default())?;
    /// let records = ["1", "2", "broken"].into_iter()
    ///     .map(|line| serde_json::from_str::<Value>(line).map(OwnedDocument::new));
    /// let error = schema.try_evaluate_owned(records, EvaluationOptions::default()).unwrap_err();
    /// assert_eq!(error.evaluation().processed(), 2);
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn try_evaluate_owned<E>(
        &self,
        documents: impl IntoIterator<Item = Result<OwnedDocument, E>>,
        options: EvaluationOptions,
    ) -> Result<Evaluation, ReplayError<E>> {
        self.try_evaluate_records(documents, options)
    }

    fn try_evaluate_records<D: ReplayDocument, E>(
        &self,
        documents: impl IntoIterator<Item = Result<D, E>>,
        options: EvaluationOptions,
    ) -> Result<Evaluation, ReplayError<E>> {
        let mut report = Evaluation {
            formats: self.formats,
            ..Evaluation::default()
        };
        let mut diagnostic_bytes = 0;
        let mut input_error = None;
        for (index, document) in documents.into_iter().enumerate() {
            let document = match document {
                Ok(document) => document,
                Err(error) => {
                    report.status = EvaluationStatus::Incomplete(EvaluationStop::InputError {
                        document_index: index as u64,
                    });
                    input_error = Some(error);
                    break;
                }
            };
            let document = document.document();
            if index == options.documents {
                report.status = EvaluationStatus::Incomplete(EvaluationStop::DocumentLimit);
                break;
            }
            if let Err(limit) = options.value_limits.check(document.value) {
                report.status = EvaluationStatus::Incomplete(EvaluationStop::ValueLimit {
                    document_index: index as u64,
                    limit,
                });
                break;
            }
            let collect = options.per_document > 0
                && report.diagnostics.len() < options.diagnostics
                && diagnostic_bytes < options.report_bytes - 512;
            // The validator can unwind during a regex match. Keep the current
            // record uncounted if the engine cannot decide its validity.
            let outcome = catch_unwind(AssertUnwindSafe(|| {
                let mut errors = collect.then(|| self.validator.iter_errors(document.value));
                let first = match &mut errors {
                    Some(errors) => errors.next(),
                    None => self.validator.validate(document.value).err(),
                };
                (first, errors)
            }));
            let (first, errors) = match outcome {
                Ok((None, _)) => {
                    report.processed += 1;
                    report.valid += 1;
                    continue;
                }
                Ok((Some(first), errors)) if !engine_failure(first.kind()) => (first, errors),
                _ => {
                    report.status = EvaluationStatus::Incomplete(EvaluationStop::EngineFailure {
                        document_index: index as u64,
                    });
                    break;
                }
            };
            report.processed += 1;
            report.invalid += 1;
            if !collect {
                report.diagnostics_truncated = true;
                continue;
            }
            for (count, error) in std::iter::once(first)
                .chain(errors.into_iter().flatten())
                .enumerate()
            {
                if engine_failure(error.kind()) {
                    report.diagnostics_truncated = true;
                    break;
                }
                if count == options.per_document || report.diagnostics.len() == options.diagnostics
                {
                    report.diagnostics_truncated = true;
                    break;
                }
                let diagnostic = Violation {
                    document_index: index as u64,
                    document_id: document.id.cloned(),
                    instance_path: error.instance_path().to_string(),
                    schema_path: error.schema_path().to_string(),
                    keyword: error.kind().keyword().to_owned(),
                };
                let available = options
                    .report_bytes
                    .saturating_sub(512)
                    .saturating_sub(diagnostic_bytes)
                    .saturating_sub(1);
                let Some(bytes) = json_size(&diagnostic, available) else {
                    report.diagnostics_truncated = true;
                    break;
                };
                diagnostic_bytes += bytes + 1;
                report.diagnostics.push(diagnostic);
            }
        }
        // Header/status overhead is reserved above; verify the complete encoded report too.
        if json_size(&report, options.report_bytes).is_none() {
            report.diagnostics.clear();
            report.diagnostics_truncated = true;
        }
        match input_error {
            Some(input_error) => Err(ReplayError {
                evaluation: report,
                input_error,
            }),
            None => Ok(report),
        }
    }

    /// Proves acceptance of this supplied replay only, not identity with an earlier profile.
    pub fn verify<'a>(
        &self,
        documents: impl IntoIterator<Item = Document<'a>>,
        options: EvaluationOptions,
    ) -> Result<VerifiedCorpus, Evaluation> {
        let evaluation = self.evaluate(documents, options);
        self.verify_evaluation(evaluation)
    }

    /// Proves acceptance of a nonempty, completely evaluated fallible replay.
    ///
    /// Completion and lookahead follow [`Self::try_evaluate`]. An input error can
    /// never produce [`VerifiedCorpus`], even when all preceding documents passed.
    ///
    /// # Errors
    ///
    /// Returns [`VerificationError::Input`] for a source failure, retaining the
    /// caller's error separately from its incomplete report. Returns
    /// [`VerificationError::Evaluation`] for an empty replay, invalid documents,
    /// or evaluation stopped by a resource limit or validator failure.
    ///
    /// ```rust
    /// use json_schema_profiler::{CompiledSchema, Document, EvaluationOptions,
    ///     SchemaOptions, VerificationError};
    /// use serde_json::json;
    ///
    /// let schema = CompiledSchema::new(&json!({"type": "integer"}), SchemaOptions::default())?;
    /// let value = json!(1);
    /// let verified = schema.try_verify(
    ///     [Ok::<_, &str>(Document::new(&value))], EvaluationOptions::default()
    /// ).unwrap();
    /// assert_eq!(verified.evaluation().valid(), 1);
    /// let result = schema.try_verify(
    ///     [Ok(Document::new(&value)), Err("read failed")], EvaluationOptions::default()
    /// );
    /// assert!(matches!(result, Err(VerificationError::Input(_))));
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn try_verify<'a, E>(
        &self,
        documents: impl IntoIterator<Item = Result<Document<'a>, E>>,
        options: EvaluationOptions,
    ) -> Result<VerifiedCorpus, VerificationError<E>> {
        let evaluation = self
            .try_evaluate(documents, options)
            .map_err(VerificationError::Input)?;
        self.verify_evaluation(evaluation)
            .map_err(VerificationError::Evaluation)
    }

    /// Verifies a nonempty complete replay of owned records.
    ///
    /// # Errors
    /// Returns coverage for invalid, empty or incomplete input.
    pub fn verify_owned(
        &self,
        documents: impl IntoIterator<Item = OwnedDocument>,
        options: EvaluationOptions,
    ) -> Result<VerifiedCorpus, Evaluation> {
        self.verify_evaluation(self.evaluate_owned(documents, options))
    }

    /// Verifies a fallible replay while dropping each owned record before requesting the next.
    ///
    /// # Errors
    /// Distinguishes source failures from invalid, empty or incomplete coverage,
    /// exactly as [`Self::try_verify`].
    pub fn try_verify_owned<E>(
        &self,
        documents: impl IntoIterator<Item = Result<OwnedDocument, E>>,
        options: EvaluationOptions,
    ) -> Result<VerifiedCorpus, VerificationError<E>> {
        let evaluation = self
            .try_evaluate_owned(documents, options)
            .map_err(VerificationError::Input)?;
        self.verify_evaluation(evaluation)
            .map_err(VerificationError::Evaluation)
    }

    fn verify_evaluation(&self, evaluation: Evaluation) -> Result<VerifiedCorpus, Evaluation> {
        if evaluation.all_valid() {
            Ok(VerifiedCorpus {
                schema: self.schema.clone(),
                evaluation,
            })
        } else {
            Err(evaluation)
        }
    }
}

impl SchemaCandidate {
    pub fn compile(&self, options: SchemaOptions) -> Result<CompiledSchema, SchemaError> {
        CompiledSchema::new(self.schema(), options)
    }
}

/// Borrowed replay input with an optional caller label.
#[derive(Clone, Copy)]
pub struct Document<'a> {
    value: &'a Value,
    id: Option<&'a DocumentId>,
}
impl<'a> Document<'a> {
    pub fn new(value: &'a Value) -> Self {
        Self { value, id: None }
    }
    pub fn with_id(mut self, id: &'a DocumentId) -> Self {
        self.id = Some(id);
        self
    }
}

/// One owned replay record. No instance values are copied into evaluation reports.
/// Construct this inside a fallible iterator to parse one record at a time.
/// Its Debug representation omits the value and ID.
pub struct OwnedDocument {
    value: Value,
    id: Option<DocumentId>,
}

impl OwnedDocument {
    pub fn new(value: Value) -> Self {
        Self { value, id: None }
    }
    pub fn with_id(mut self, id: DocumentId) -> Self {
        self.id = Some(id);
        self
    }
}

impl fmt::Debug for OwnedDocument {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OwnedDocument").finish_non_exhaustive()
    }
}

trait ReplayDocument {
    fn document(&self) -> Document<'_>;
}
impl ReplayDocument for Document<'_> {
    fn document(&self) -> Document<'_> {
        Document {
            value: self.value,
            id: self.id,
        }
    }
}
impl ReplayDocument for OwnedDocument {
    fn document(&self) -> Document<'_> {
        Document {
            value: &self.value,
            id: self.id.as_ref(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct EvaluationOptions {
    documents: usize,
    diagnostics: usize,
    per_document: usize,
    report_bytes: usize,
    value_limits: ValueLimits,
}
impl Default for EvaluationOptions {
    fn default() -> Self {
        Self {
            documents: 1_000_000,
            diagnostics: 256,
            per_document: 8,
            report_bytes: 1_000_000,
            value_limits: ValueLimits::default(),
        }
    }
}
impl EvaluationOptions {
    pub fn with_document_limit(mut self, limit: usize) -> Self {
        self.documents = limit;
        self
    }
    pub fn with_diagnostic_limits(mut self, total: usize, per_document: usize) -> Self {
        self.diagnostics = total;
        self.per_document = per_document;
        self
    }
    pub fn with_value_limits(mut self, limits: ValueLimits) -> Self {
        self.value_limits = limits;
        self
    }
    pub fn with_report_bytes(mut self, bytes: usize) -> Result<Self, ProfileError> {
        if bytes < 512 {
            return Err(ProfileError::InvalidOptions(
                "evaluation reports require at least 512 bytes".into(),
            ));
        }
        self.report_bytes = bytes;
        Ok(self)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Violation {
    document_index: u64,
    document_id: Option<DocumentId>,
    instance_path: String,
    schema_path: String,
    keyword: String,
}
impl Violation {
    pub fn document_index(&self) -> u64 {
        self.document_index
    }
    pub fn document_id(&self) -> Option<&DocumentId> {
        self.document_id.as_ref()
    }
    pub fn instance_path(&self) -> &str {
        &self.instance_path
    }
    pub fn schema_path(&self) -> &str {
        &self.schema_path
    }
    pub fn keyword(&self) -> &str {
        &self.keyword
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum EvaluationStop {
    DocumentLimit,
    /// The input source failed before this zero-based record could be evaluated.
    /// The caller's error is retained separately in [`ReplayError`].
    InputError {
        document_index: u64,
    },
    ValueLimit {
        document_index: u64,
        limit: ValueLimit,
    },
    EngineFailure {
        document_index: u64,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(tag = "status", content = "detail", rename_all = "snake_case")]
pub enum EvaluationStatus {
    #[default]
    Complete,
    Incomplete(EvaluationStop),
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Evaluation {
    formats: FormatPolicy,
    processed: u64,
    valid: u64,
    invalid: u64,
    status: EvaluationStatus,
    diagnostics: Vec<Violation>,
    diagnostics_truncated: bool,
}
impl Evaluation {
    pub fn format_policy(&self) -> FormatPolicy {
        self.formats
    }
    pub fn processed(&self) -> u64 {
        self.processed
    }
    pub fn valid(&self) -> u64 {
        self.valid
    }
    pub fn invalid(&self) -> u64 {
        self.invalid
    }
    pub fn status(&self) -> &EvaluationStatus {
        &self.status
    }
    pub fn diagnostics(&self) -> &[Violation] {
        &self.diagnostics
    }
    pub fn diagnostics_truncated(&self) -> bool {
        self.diagnostics_truncated
    }
    pub fn all_valid(&self) -> bool {
        self.status == EvaluationStatus::Complete && self.processed > 0 && self.invalid == 0
    }
}

/// A caller input error paired with the incomplete evaluation preceding it.
///
/// The report retains no input error payload. This wrapper owns the original
/// error, which may contain sensitive data; it is not serializable and its
/// `Debug`/`Display` output omits the payload. Access it explicitly through
/// [`Self::input_error`], [`Self::into_parts`], or [`Error::source`]. No error trait
/// bounds are required to evaluate or recover the caller's error.
pub struct ReplayError<E> {
    evaluation: Evaluation,
    input_error: E,
}

impl<E> ReplayError<E> {
    /// Returns the incomplete report for records evaluated before the source failed.
    pub fn evaluation(&self) -> &Evaluation {
        &self.evaluation
    }

    /// Borrows the original caller error, which may contain sensitive data.
    pub fn input_error(&self) -> &E {
        &self.input_error
    }

    /// Recovers the bounded report and the original error without cloning either.
    pub fn into_parts(self) -> (Evaluation, E) {
        (self.evaluation, self.input_error)
    }
}

impl<E> fmt::Debug for ReplayError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReplayError")
            .field("evaluation", &self.evaluation)
            .finish_non_exhaustive()
    }
}

impl<E> fmt::Display for ReplayError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("replay input failed")
    }
}

impl<E: Error + 'static> Error for ReplayError<E> {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&self.input_error)
    }
}

/// A failed fallible verification, with source failure and coverage failure distinct.
pub enum VerificationError<E> {
    /// The input source failed; includes its original error and incomplete report.
    Input(ReplayError<E>),
    /// Evaluation was empty, rejected documents, or stopped before completion.
    Evaluation(Evaluation),
}

impl<E> VerificationError<E> {
    /// Returns the bounded report for either failure kind.
    pub fn evaluation(&self) -> &Evaluation {
        match self {
            Self::Input(error) => error.evaluation(),
            Self::Evaluation(evaluation) => evaluation,
        }
    }
}

impl<E> fmt::Debug for VerificationError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Input(error) => f.debug_tuple("Input").field(error).finish(),
            Self::Evaluation(evaluation) => f.debug_tuple("Evaluation").field(evaluation).finish(),
        }
    }
}

impl<E> fmt::Display for VerificationError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Input(error) => error.fmt(f),
            Self::Evaluation(_) => f.write_str("replay did not establish complete valid coverage"),
        }
    }
}

impl<E: Error + 'static> Error for VerificationError<E> {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Input(error) => Some(error),
            Self::Evaluation(_) => None,
        }
    }
}

/// Evidence that every document of one nonempty, completely evaluated replay passed.
/// Obtain this through [`CompiledSchema::verify`] or [`CompiledSchema::try_verify`].
/// It retains the schema and evaluation report, not the replay's document values.
/// It does not identify the dataset or guarantee acceptance of future documents.
/// Callers cannot construct it from an unchecked report:
///
/// ```rust,compile_fail
/// use json_schema_profiler::{Evaluation, VerifiedCorpus};
/// use serde_json::json;
/// let fabricated = VerifiedCorpus {
///     schema: json!(true),
///     evaluation: Evaluation::default(),
/// };
/// ```
#[derive(Clone, Debug, Serialize)]
pub struct VerifiedCorpus {
    schema: Value,
    evaluation: Evaluation,
}
impl VerifiedCorpus {
    pub fn schema(&self) -> &Value {
        &self.schema
    }
    pub fn evaluation(&self) -> &Evaluation {
        &self.evaluation
    }
}

fn engine_failure(kind: &ValidationErrorKind) -> bool {
    match kind {
        ValidationErrorKind::BacktrackLimitExceeded { .. }
        | ValidationErrorKind::Referencing(_) => true,
        ValidationErrorKind::AnyOf { context }
        | ValidationErrorKind::OneOfMultipleValid { context }
        | ValidationErrorKind::OneOfNotValid { context } => context
            .iter()
            .flatten()
            .any(|error| engine_failure(error.kind())),
        ValidationErrorKind::PropertyNames { error } => engine_failure(error.kind()),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;
    use serde_json::json;

    #[rstest]
    #[case(0)]
    #[case(8)]
    fn validator_unwind_leaves_the_current_document_unverified(#[case] diagnostics: usize) {
        let schema = json!({"format": "test-format"});
        let validator = jsonschema::draft202012::options()
            .should_validate_formats(true)
            .with_format("test-format", |value: &str| {
                assert_eq!(value, "ok", "simulated validator failure");
                true
            })
            .build(&schema)
            .unwrap();
        let compiled = CompiledSchema {
            schema,
            validator,
            formats: FormatPolicy::Assert,
        };
        let input = [json!("ok"), json!("stop"), json!("ok")];
        let report = compiled
            .verify(
                input.iter().map(Document::new),
                EvaluationOptions::default().with_diagnostic_limits(diagnostics, diagnostics),
            )
            .expect_err("an engine failure cannot certify a replay");
        assert_eq!(
            report.status(),
            &EvaluationStatus::Incomplete(EvaluationStop::EngineFailure { document_index: 1 })
        );
        assert_eq!(
            (report.processed(), report.valid(), report.invalid()),
            (1, 1, 0)
        );
    }
}
