use crate::types::{Finding, Location, RuleViolation, Severity};
use std::fs;
use std::path::Path;
use uuid::Uuid;

/// Parsed contents of a Clausura SARIF v2.1.0 artifact.
#[derive(Debug, Clone)]
pub struct ParsedSarifReport {
    pub findings: Vec<Finding>,
    pub incomplete: bool,
    pub incomplete_reason: Option<String>,
    /// Authoritative gate exit code when recorded by Clausura (`runs[0].properties.clausura.exitCode`).
    /// `None` for external or legacy SARIF files that do not embed a gate verdict.
    pub exit_code: Option<u32>,
    /// Authoritative rule violations when recorded by Clausura.
    pub violations: Vec<RuleViolation>,
}

/// SARIF v2.1.0 output formatter.
pub struct SarifFormatter;

impl SarifFormatter {
    /// Convert findings to SARIF JSON string.
    pub fn to_string(findings: &[Finding]) -> Result<String, serde_json::Error> {
        Self::to_string_with_status(findings, false, None)
    }

    /// Convert findings to SARIF JSON string, marking the run as incomplete
    /// (agent loop truncated or iteration limit reached) when requested.
    /// `reason` is the machine-readable `IncompleteReason` code, written to
    /// `invocations[0].properties.incompleteReason` so CI can tell context
    /// limits apart from iteration caps, timeouts, and malformed answers.
    pub fn to_string_with_status(
        findings: &[Finding],
        incomplete: bool,
        reason: Option<&str>,
    ) -> Result<String, serde_json::Error> {
        let sarif = Self::build_sarif(findings, incomplete, reason, None, &[]);
        serde_json::to_string_pretty(&sarif)
    }

    /// Convert findings and authoritative gate verdict metadata to SARIF JSON.
    pub fn to_string_with_verdict(
        findings: &[Finding],
        incomplete: bool,
        reason: Option<&str>,
        exit_code: Option<u32>,
        violations: &[RuleViolation],
    ) -> Result<String, serde_json::Error> {
        let sarif = Self::build_sarif(findings, incomplete, reason, exit_code, violations);
        serde_json::to_string_pretty(&sarif)
    }

    /// Write SARIF output to a file.
    pub fn write_to_file(
        findings: &[Finding],
        path: &Path,
    ) -> Result<(), Box<dyn std::error::Error>> {
        Self::write_to_file_with_status(findings, path, false, None)
    }

    /// Write SARIF output to a file, marking the run as incomplete when
    /// requested (see [`SarifFormatter::to_string_with_status`]).
    pub fn write_to_file_with_status(
        findings: &[Finding],
        path: &Path,
        incomplete: bool,
        reason: Option<&str>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        Self::write_to_file_with_verdict(findings, path, incomplete, reason, None, &[])
    }

    /// Write SARIF output including the authoritative Clausura gate `exit_code`
    /// and `violations` so standalone `clausura publish --sarif` preserves exact
    /// gating decisions without guessing from finding severities.
    pub fn write_to_file_with_verdict(
        findings: &[Finding],
        path: &Path,
        incomplete: bool,
        reason: Option<&str>,
        exit_code: Option<u32>,
        violations: &[RuleViolation],
    ) -> Result<(), Box<dyn std::error::Error>> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let content =
            Self::to_string_with_verdict(findings, incomplete, reason, exit_code, violations)?;
        fs::write(path, content)?;
        Ok(())
    }

    fn build_sarif(
        findings: &[Finding],
        incomplete: bool,
        reason: Option<&str>,
        exit_code: Option<u32>,
        violations: &[RuleViolation],
    ) -> serde_json::Value {
        let results: Vec<serde_json::Value> =
            findings.iter().map(Self::finding_to_result).collect();

        let mut seen_rules = std::collections::HashSet::new();
        let rules: Vec<serde_json::Value> = findings
            .iter()
            .filter(|f| seen_rules.insert(f.rule_id.as_str()))
            .map(|f| serde_json::json!({ "id": f.rule_id }))
            .collect();

        let mut run = serde_json::json!({
            "tool": {
                "driver": {
                    "name": "Clausura",
                    "version": crate::build_info::VERSION,
                    "informationUri": "https://github.com/liuyanghejerry/Clausura",
                    "rules": rules
                }
            },
            "results": results
        });

        if incomplete {
            run["properties"] = serde_json::json!({
                "incomplete": true,
                "status": "incomplete"
            });
            run["invocations"] = serde_json::json!([{
                "executionSuccessful": false,
                "properties": {
                    "incompleteReason": reason.unwrap_or("incomplete")
                }
            }]);
        }

        if let Some(code) = exit_code {
            run["properties"]["clausura"] = serde_json::json!({
                "exitCode": code,
                "violations": violations,
            });
        }

        let ci = crate::ci::context();
        if ci.repo.is_some()
            || ci.pr_number.is_some()
            || ci.commit_sha.is_some()
            || ci.branch.is_some()
        {
            run["properties"]["ci"] = serde_json::to_value(ci).unwrap_or_default();
        }

        serde_json::json!({
            "$schema": "https://json.schemastore.org/sarif-2.1.0.json",
            "version": "2.1.0",
            "runs": [run]
        })
    }

    fn severity_to_level(severity: &Severity) -> &'static str {
        match severity {
            Severity::Error => "error",
            Severity::Warning => "warning",
            Severity::Info => "note",
            Severity::Hint => "none",
        }
    }

    fn finding_to_result(finding: &Finding) -> serde_json::Value {
        let mut result = serde_json::json!({
            "ruleId": finding.rule_id,
            "level": Self::severity_to_level(&finding.severity),
            "message": {
                "text": finding.message
            },
            "partialFingerprints": {
                "clausura/findingFingerprint/v1": crate::suppression::finding_fingerprint(finding)
            }
        });

        if !finding.evidence.trim().is_empty() {
            result["properties"] = serde_json::json!({
                "evidence": finding.evidence
            });
        }

        if let Some(loc) = &finding.location {
            let mut physical = serde_json::json!({
                "artifactLocation": {
                    "uri": loc.file
                }
            });
            // SARIF v2.1.0 requires `startLine >= 1` and `endLine >= startLine`.
            // File-level findings (`line_start == 0`) omit `region` cleanly.
            if loc.line_start >= 1 {
                let end_line = loc.line_end.max(loc.line_start);
                physical["region"] = serde_json::json!({
                    "startLine": loc.line_start,
                    "endLine": end_line
                });
                if let Some(ref suggestion) = finding.suggestion {
                    if !suggestion.trim().is_empty() {
                        result["fixes"] = serde_json::json!([{
                            "description": {
                                "text": "Apply suggested fix"
                            },
                            "artifactChanges": [{
                                "artifactLocation": {
                                    "uri": loc.file
                                },
                                "replacements": [{
                                    "deletedRegion": {
                                        "startLine": loc.line_start,
                                        "endLine": end_line
                                    },
                                    "insertedContent": {
                                        "text": format!("{suggestion}\n")
                                    }
                                }]
                            }]
                        }]);
                    }
                }
            }
            result["locations"] = serde_json::json!([{
                "physicalLocation": physical
            }]);
        }

        result
    }

    /// Reconstruct findings and incomplete status from a Clausura SARIF v2.1.0
    /// document (used by `clausura publish` when publishing from saved artifacts).
    pub fn parse_report(sarif_json: &str) -> Result<(Vec<Finding>, bool, Option<String>), String> {
        let parsed = Self::parse_full_report(sarif_json)?;
        Ok((parsed.findings, parsed.incomplete, parsed.incomplete_reason))
    }

    /// Reconstruct findings, incomplete status, and authoritative gate verdict
    /// (when recorded under `runs[0].properties.clausura`) from SARIF JSON.
    pub fn parse_full_report(sarif_json: &str) -> Result<ParsedSarifReport, String> {
        let root: serde_json::Value =
            serde_json::from_str(sarif_json).map_err(|e| format!("Invalid SARIF JSON: {e}"))?;
        let run = root
            .get("runs")
            .and_then(|r| r.as_array())
            .and_then(|arr| arr.first())
            .ok_or_else(|| "SARIF document contains no runs[0] entry".to_string())?;

        let incomplete = run
            .get("properties")
            .and_then(|p| p.get("incomplete"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
            || run
                .get("invocations")
                .and_then(|inv| inv.as_array())
                .and_then(|arr| arr.first())
                .and_then(|i| i.get("executionSuccessful"))
                .and_then(|v| v.as_bool())
                == Some(false);

        let incomplete_reason = run
            .get("invocations")
            .and_then(|inv| inv.as_array())
            .and_then(|arr| arr.first())
            .and_then(|i| i.get("properties"))
            .and_then(|p| p.get("incompleteReason"))
            .and_then(|v| v.as_str())
            .map(str::to_string);

        let clausura_props = run.get("properties").and_then(|p| p.get("clausura"));
        let exit_code = clausura_props
            .and_then(|c| c.get("exitCode"))
            .and_then(|v| v.as_u64())
            .map(|n| n as u32);
        let violations: Vec<RuleViolation> = clausura_props
            .and_then(|c| c.get("violations"))
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();

        let mut findings = Vec::new();
        if let Some(results) = run.get("results").and_then(|r| r.as_array()) {
            for res in results {
                let rule_id = res
                    .get("ruleId")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown")
                    .to_string();
                let severity = match res
                    .get("level")
                    .and_then(|v| v.as_str())
                    .unwrap_or("warning")
                {
                    "error" => Severity::Error,
                    "warning" => Severity::Warning,
                    "note" => Severity::Info,
                    "none" => Severity::Hint,
                    _ => Severity::Warning,
                };
                let message = res
                    .get("message")
                    .and_then(|m| m.get("text"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let evidence = res
                    .get("properties")
                    .and_then(|p| p.get("evidence"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();

                let location = res
                    .get("locations")
                    .and_then(|l| l.as_array())
                    .and_then(|arr| arr.first())
                    .and_then(|l| l.get("physicalLocation"))
                    .and_then(|phys| {
                        let file = phys
                            .get("artifactLocation")
                            .and_then(|a| a.get("uri"))
                            .and_then(|u| u.as_str())?
                            .to_string();
                        let (line_start, line_end) = match phys.get("region") {
                            Some(reg) => {
                                let s = reg.get("startLine").and_then(|v| v.as_u64()).unwrap_or(0)
                                    as u32;
                                let e = reg
                                    .get("endLine")
                                    .and_then(|v| v.as_u64())
                                    .unwrap_or(s as u64)
                                    as u32;
                                (s, e.max(s))
                            }
                            None => (0, 0),
                        };
                        Some(Location {
                            file,
                            line_start,
                            line_end,
                            column_start: 1,
                            column_end: 1,
                        })
                    });

                let suggestion = res
                    .get("fixes")
                    .and_then(|f| f.as_array())
                    .and_then(|arr| arr.first())
                    .and_then(|fix| fix.get("artifactChanges"))
                    .and_then(|ac| ac.as_array())
                    .and_then(|arr| arr.first())
                    .and_then(|c| c.get("replacements"))
                    .and_then(|rep| rep.as_array())
                    .and_then(|arr| arr.first())
                    .and_then(|r| r.get("insertedContent"))
                    .and_then(|ic| ic.get("text"))
                    .and_then(|t| t.as_str())
                    .and_then(crate::suppression::clean_suggestion_text);

                findings.push(Finding {
                    id: Uuid::new_v4(),
                    rule_id,
                    severity,
                    message,
                    location,
                    evidence,
                    suggestion,
                });
            }
        }

        Ok(ParsedSarifReport {
            findings,
            incomplete,
            incomplete_reason,
            exit_code,
            violations,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{Location, Severity};
    use uuid::Uuid;

    fn make_finding(severity: Severity, has_location: bool) -> Finding {
        Finding {
            id: Uuid::new_v4(),
            rule_id: "TEST".into(),
            severity,
            message: "Test finding".into(),
            location: if has_location {
                Some(Location {
                    file: "src/main.rs".into(),
                    line_start: 10,
                    line_end: 12,
                    column_start: 1,
                    column_end: 5,
                })
            } else {
                None
            },
            evidence: "evidence text".into(),
            suggestion: None,
        }
    }

    #[test]
    fn test_zero_findings() {
        let sarif = SarifFormatter::to_string(&[]).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&sarif).unwrap();
        assert_eq!(parsed["version"], "2.1.0");
        assert_eq!(parsed["runs"][0]["results"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn test_single_finding_with_location() {
        let finding = make_finding(Severity::Error, true);
        let sarif = SarifFormatter::to_string(&[finding]).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&sarif).unwrap();
        let results = parsed["runs"][0]["results"].as_array().unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0]["level"], "error");
        assert_eq!(
            results[0]["locations"][0]["physicalLocation"]["artifactLocation"]["uri"],
            "src/main.rs"
        );
        assert_eq!(
            results[0]["locations"][0]["physicalLocation"]["region"]["startLine"],
            10
        );
    }

    #[test]
    fn test_single_finding_without_location() {
        let finding = make_finding(Severity::Warning, false);
        let sarif = SarifFormatter::to_string(&[finding]).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&sarif).unwrap();
        let results = parsed["runs"][0]["results"].as_array().unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0]["level"], "warning");
        // locations should not be present (not null, not empty array)
        assert!(results[0].get("locations").is_none());
    }

    #[test]
    fn test_multiple_findings() {
        let findings = vec![
            make_finding(Severity::Error, true),
            make_finding(Severity::Warning, true),
            make_finding(Severity::Info, true),
            make_finding(Severity::Hint, false),
        ];
        let sarif = SarifFormatter::to_string(&findings).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&sarif).unwrap();
        let results = parsed["runs"][0]["results"].as_array().unwrap();
        assert_eq!(results.len(), 4);
        assert_eq!(results[0]["level"], "error");
        assert_eq!(results[1]["level"], "warning");
        assert_eq!(results[2]["level"], "note");
        assert_eq!(results[3]["level"], "none");
    }

    #[test]
    fn test_severity_mapping() {
        assert_eq!(SarifFormatter::severity_to_level(&Severity::Error), "error");
        assert_eq!(
            SarifFormatter::severity_to_level(&Severity::Warning),
            "warning"
        );
        assert_eq!(SarifFormatter::severity_to_level(&Severity::Info), "note");
        assert_eq!(SarifFormatter::severity_to_level(&Severity::Hint), "none");
    }

    #[test]
    fn test_write_to_file() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("output.sarif");
        let finding = make_finding(Severity::Error, true);
        SarifFormatter::write_to_file(&[finding], &path).unwrap();
        assert!(path.exists());
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.contains("Clausura"));
    }

    #[test]
    fn test_incomplete_run_annotated() {
        let sarif = SarifFormatter::to_string_with_status(&[], true, None).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&sarif).unwrap();
        assert_eq!(parsed["runs"][0]["properties"]["incomplete"], true);
        assert_eq!(parsed["runs"][0]["properties"]["status"], "incomplete");
        assert_eq!(
            parsed["runs"][0]["invocations"][0]["executionSuccessful"],
            false
        );
        assert_eq!(
            parsed["runs"][0]["invocations"][0]["properties"]["incompleteReason"],
            "incomplete"
        );
    }

    #[test]
    fn test_incomplete_run_reason_code_written() {
        let sarif =
            SarifFormatter::to_string_with_status(&[], true, Some("context_limit")).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&sarif).unwrap();
        assert_eq!(
            parsed["runs"][0]["invocations"][0]["properties"]["incompleteReason"],
            "context_limit"
        );
    }

    #[test]
    fn test_complete_run_not_annotated() {
        // CI metadata may exist under properties, but incomplete annotations
        // must be absent (not emit "incomplete": false).
        for sarif in [
            SarifFormatter::to_string(&[]).unwrap(),
            SarifFormatter::to_string_with_status(&[], false, None).unwrap(),
        ] {
            let parsed: serde_json::Value = serde_json::from_str(&sarif).unwrap();
            assert!(parsed["runs"][0]["properties"]["incomplete"].is_null());
            assert!(parsed["runs"][0]["properties"]["status"].is_null());
            assert!(parsed["runs"][0].get("invocations").is_none());
        }
    }

    #[test]
    fn test_file_level_finding_omits_zero_line_region_and_adds_metadata() {
        let file_level = Finding {
            id: Uuid::new_v4(),
            rule_id: "sql-injection".into(),
            severity: Severity::Error,
            message: "File-level issue".into(),
            location: Some(Location {
                file: "src/db.rs".into(),
                line_start: 0,
                line_end: 0,
                column_start: 0,
                column_end: 0,
            }),
            evidence: "SELECT *".into(),
            suggestion: None,
        };
        let inverted = Finding {
            id: Uuid::new_v4(),
            rule_id: "sql-injection".into(),
            severity: Severity::Warning,
            message: "Inverted lines".into(),
            location: Some(Location {
                file: "src/db.rs".into(),
                line_start: 20,
                line_end: 10,
                column_start: 1,
                column_end: 1,
            }),
            evidence: "SELECT 1".into(),
            suggestion: None,
        };

        let sarif = SarifFormatter::to_string(&[file_level, inverted]).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&sarif).unwrap();

        let rules = parsed["runs"][0]["tool"]["driver"]["rules"]
            .as_array()
            .unwrap();
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0]["id"], "sql-injection");

        let r0 = &parsed["runs"][0]["results"][0];
        assert!(
            r0["locations"][0]["physicalLocation"]
                .get("region")
                .is_none(),
            "startLine=0 must be omitted to satisfy SARIF v2.1.0 schema"
        );
        assert!(r0["partialFingerprints"]["clausura/findingFingerprint/v1"]
            .as_str()
            .is_some_and(|s| !s.is_empty()));

        let r1 = &parsed["runs"][0]["results"][1];
        assert_eq!(
            r1["locations"][0]["physicalLocation"]["region"]["startLine"],
            20
        );
        assert_eq!(
            r1["locations"][0]["physicalLocation"]["region"]["endLine"],
            20
        );
    }

    #[test]
    fn test_sarif_fixes_emission_and_parse_report_roundtrip() {
        let mut f = make_finding(Severity::Error, true);
        f.suggestion = Some("    let safe = sanitize(input);".into());
        let sarif =
            SarifFormatter::to_string_with_status(std::slice::from_ref(&f), true, Some("timeout"))
                .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&sarif).unwrap();
        let fix = &parsed["runs"][0]["results"][0]["fixes"][0];
        assert_eq!(fix["description"]["text"], "Apply suggested fix");
        let rep = &fix["artifactChanges"][0]["replacements"][0];
        assert_eq!(rep["deletedRegion"]["startLine"], 10);
        assert_eq!(rep["deletedRegion"]["endLine"], 12);
        assert_eq!(
            rep["insertedContent"]["text"],
            "    let safe = sanitize(input);\n"
        );

        let (roundtrip, incomplete, reason) = SarifFormatter::parse_report(&sarif).unwrap();
        assert!(incomplete);
        assert_eq!(reason.as_deref(), Some("timeout"));
        assert_eq!(roundtrip.len(), 1);
        assert_eq!(roundtrip[0].rule_id, "TEST");
        assert_eq!(roundtrip[0].evidence, "evidence text");
        assert_eq!(
            roundtrip[0].suggestion.as_deref(),
            Some("    let safe = sanitize(input);")
        );
        assert_eq!(
            crate::suppression::finding_fingerprint(&roundtrip[0]),
            crate::suppression::finding_fingerprint(&f)
        );
    }
}
