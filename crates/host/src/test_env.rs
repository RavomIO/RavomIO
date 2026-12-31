//! Pinned host test environment manifest and CLI resolver.
//!
//! Ensures automated simulator / UI tests always start with explicit theme,
//! font size, DPI scale, locale, reduced-motion preference, font source, and
//! virtual clock origin instead of inheriting the operator's host settings.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

/// Explicit UI theme mode for automated test runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThemeMode {
    Light,
    Dark,
    HighContrast,
}

impl ThemeMode {
    /// Canonical string representation used in manifests and CLI flags.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Light => "light",
            Self::Dark => "dark",
            Self::HighContrast => "high-contrast",
        }
    }

    /// Parses a theme mode from a string.
    pub fn parse(value: &str) -> Result<Self, TestEnvError> {
        match value.trim().to_ascii_lowercase().as_str() {
            "light" => Ok(Self::Light),
            "dark" => Ok(Self::Dark),
            "high-contrast" | "high_contrast" => Ok(Self::HighContrast),
            other => Err(TestEnvError::InvalidValue {
                field: "theme",
                value: other.to_string(),
            }),
        }
    }
}

/// Explicit font source for a test environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FontSource {
    /// Built-in font bundled with the host/UI crate.
    Builtin { name: String },
    /// External font file path.
    File { path: PathBuf },
}

impl FontSource {
    /// Parses a font source from `builtin:<name>` or a file path.
    pub fn parse(value: &str) -> Result<Self, TestEnvError> {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            return Err(TestEnvError::InvalidValue {
                field: "font",
                value: value.to_string(),
            });
        }
        if let Some(name) = trimmed.strip_prefix("builtin:") {
            if name.is_empty() {
                return Err(TestEnvError::InvalidValue {
                    field: "font",
                    value: value.to_string(),
                });
            }
            return Ok(Self::Builtin {
                name: name.to_string(),
            });
        }
        Ok(Self::File {
            path: PathBuf::from(trimmed),
        })
    }

    /// Formats the font source for manifests and CLI reproduction commands.
    pub fn to_spec(&self) -> String {
        match self {
            Self::Builtin { name } => format!("builtin:{name}"),
            Self::File { path } => path.display().to_string(),
        }
    }
}

/// Unresolved host test environment configuration.
#[derive(Debug, Clone, PartialEq)]
pub struct TestEnvConfig {
    pub theme: ThemeMode,
    pub font_size_px: u16,
    pub dpi_scale: f32,
    pub locale: String,
    pub reduced_motion: bool,
    pub virtual_origin_ms: u64,
    pub font_source: FontSource,
}

impl Default for TestEnvConfig {
    fn default() -> Self {
        Self {
            theme: ThemeMode::Dark,
            font_size_px: 14,
            dpi_scale: 1.0,
            locale: "en-US".to_string(),
            reduced_motion: true,
            virtual_origin_ms: 0,
            font_source: FontSource::Builtin {
                name: "default".to_string(),
            },
        }
    }
}

impl TestEnvConfig {
    /// Builds a CLI command line that reproduces this exact environment.
    pub fn reproduce_command(&self, bin: &str) -> String {
        format!(
            "{bin} --theme {} --font-size {} --dpi-scale {} --locale {} --reduced-motion {} --virtual-origin-ms {} --font {}",
            self.theme.as_str(),
            self.font_size_px,
            self.dpi_scale,
            self.locale,
            self.reduced_motion,
            self.virtual_origin_ms,
            quote_arg(&self.font_source.to_spec()),
        )
    }

    /// Parses CLI flags into a [`TestEnvConfig`], starting from [`Self::default`].
    ///
    /// Supported flags:
    /// `--manifest <path>`, `--theme <light|dark|high-contrast>`,
    /// `--font-size <px>`, `--dpi-scale <factor>`, `--locale <tag>`,
    /// `--reduced-motion <true|false>`, `--virtual-origin-ms <ms>`,
    /// `--font <builtin:name|path>`.
    pub fn from_cli_args(args: &[String]) -> Result<Self, TestEnvError> {
        let mut config = Self::default();
        let mut i = 0;
        while i < args.len() {
            let flag = args[i].as_str();
            let value = args
                .get(i + 1)
                .ok_or_else(|| TestEnvError::MissingFlagValue {
                    flag: flag.to_string(),
                })?;
            match flag {
                "--manifest" => {
                    let text = fs::read_to_string(value).map_err(|err| {
                        TestEnvError::ManifestIo {
                            path: PathBuf::from(value),
                            message: err.to_string(),
                        }
                    })?;
                    config = Self::parse_manifest(&text)?;
                }
                "--theme" => config.theme = ThemeMode::parse(value)?,
                "--font-size" => {
                    config.font_size_px =
                        value.parse::<u16>().map_err(|_| TestEnvError::InvalidValue {
                            field: "font-size",
                            value: value.clone(),
                        })?;
                }
                "--dpi-scale" => {
                    config.dpi_scale =
                        value.parse::<f32>().map_err(|_| TestEnvError::InvalidValue {
                            field: "dpi-scale",
                            value: value.clone(),
                        })?;
                }
                "--locale" => config.locale = value.trim().to_string(),
                "--reduced-motion" => {
                    config.reduced_motion =
                        value.parse::<bool>().map_err(|_| TestEnvError::InvalidValue {
                            field: "reduced-motion",
                            value: value.clone(),
                        })?;
                }
                "--virtual-origin-ms" => {
                    config.virtual_origin_ms =
                        value.parse::<u64>().map_err(|_| TestEnvError::InvalidValue {
                            field: "virtual-origin-ms",
                            value: value.clone(),
                        })?;
                }
                "--font" => config.font_source = FontSource::parse(value)?,
                other => {
                    return Err(TestEnvError::UnknownFlag {
                        flag: other.to_string(),
                    });
                }
            }
            i += 2;
        }
        Ok(config)
    }

    /// Parses a deterministic `key=value` manifest document.
    pub fn parse_manifest(text: &str) -> Result<Self, TestEnvError> {
        let mut config = Self::default();
        for raw_line in text.lines() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (key, val) = line.split_once('=').ok_or_else(|| TestEnvError::InvalidValue {
                field: "manifest",
                value: line.to_string(),
            })?;
            let key = key.trim();
            let val = val.trim();
            match key {
                "theme" => config.theme = ThemeMode::parse(val)?,
                "font_size_px" => {
                    config.font_size_px =
                        val.parse::<u16>().map_err(|_| TestEnvError::InvalidValue {
                            field: "font_size_px",
                            value: val.to_string(),
                        })?;
                }
                "dpi_scale" => {
                    config.dpi_scale =
                        val.parse::<f32>().map_err(|_| TestEnvError::InvalidValue {
                            field: "dpi_scale",
                            value: val.to_string(),
                        })?;
                }
                "locale" => config.locale = val.to_string(),
                "reduced_motion" => {
                    config.reduced_motion =
                        val.parse::<bool>().map_err(|_| TestEnvError::InvalidValue {
                            field: "reduced_motion",
                            value: val.to_string(),
                        })?;
                }
                "virtual_origin_ms" => {
                    config.virtual_origin_ms =
                        val.parse::<u64>().map_err(|_| TestEnvError::InvalidValue {
                            field: "virtual_origin_ms",
                            value: val.to_string(),
                        })?;
                }
                "font" => config.font_source = FontSource::parse(val)?,
                _ => {
                    return Err(TestEnvError::UnknownFlag {
                        flag: key.to_string(),
                    });
                }
            }
        }
        Ok(config)
    }
}

/// Resolved, validated host test environment snapshot ready to persist alongside
/// automated test runs or action scripts.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedTestEnv {
    pub theme: ThemeMode,
    pub font_size_px: u16,
    pub dpi_scale: f32,
    pub locale: String,
    pub reduced_motion: bool,
    pub virtual_origin_ms: u64,
    pub font_source: FontSource,
    pub font_resolved_source: String,
}

impl ResolvedTestEnv {
    /// Returns the effective starting line height in physical pixels, computed
    /// strictly from the pinned manifest values (never from host DPI or locale).
    pub fn initial_line_height_px(&self) -> u32 {
        let base = f32::from(self.font_size_px) * self.dpi_scale * 1.25;
        base.round().max(1.0) as u32
    }

    /// Serializes the resolved environment to a deterministic `key=value` manifest.
    pub fn to_manifest_text(&self) -> String {
        format!(
            "theme={}\nfont_size_px={}\ndpi_scale={}\nlocale={}\nreduced_motion={}\nvirtual_origin_ms={}\nfont={}\nfont_resolved_source={}\n",
            self.theme.as_str(),
            self.font_size_px,
            self.dpi_scale,
            self.locale,
            self.reduced_motion,
            self.virtual_origin_ms,
            self.font_source.to_spec(),
            self.font_resolved_source,
        )
    }

    /// Builds a single CLI command that reproduces this exact resolved environment.
    pub fn reproduce_command(&self, bin: &str) -> String {
        format!(
            "{bin} --theme {} --font-size {} --dpi-scale {} --locale {} --reduced-motion {} --virtual-origin-ms {} --font {}",
            self.theme.as_str(),
            self.font_size_px,
            self.dpi_scale,
            self.locale,
            self.reduced_motion,
            self.virtual_origin_ms,
            quote_arg(&self.font_source.to_spec()),
        )
    }
}

/// Errors produced when parsing or resolving a host test environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TestEnvError {
    MissingFlagValue { flag: String },
    UnknownFlag { flag: String },
    InvalidValue { field: &'static str, value: String },
    ManifestIo { path: PathBuf, message: String },
    MissingFont { spec: String },
}

impl TestEnvError {
    /// Formats a failure report containing the error reason and a single command
    /// that restores the requested environment.
    pub fn format_failure_report(&self, config: &TestEnvConfig, bin: &str) -> String {
        format!(
            "test-env error: {self}\nreproduce: {}",
            config.reproduce_command(bin)
        )
    }
}

impl fmt::Display for TestEnvError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingFlagValue { flag } => write!(f, "missing value for flag `{flag}`"),
            Self::UnknownFlag { flag } => write!(f, "unknown flag or key `{flag}`"),
            Self::InvalidValue { field, value } => {
                write!(f, "invalid value `{value}` for `{field}`")
            }
            Self::ManifestIo { path, message } => {
                write!(f, "failed to read manifest `{}`: {message}", path.display())
            }
            Self::MissingFont { spec } => write!(f, "required font not found: `{spec}`"),
        }
    }
}

impl std::error::Error for TestEnvError {}

const BUILTIN_FONTS: &[&str] = &["default", "mono"];

/// Resolves and validates a [`TestEnvConfig`] without consulting host locale or DPI.
pub fn resolve_test_env(config: &TestEnvConfig) -> Result<ResolvedTestEnv, TestEnvError> {
    if config.font_size_px == 0 {
        return Err(TestEnvError::InvalidValue {
            field: "font_size_px",
            value: "0".to_string(),
        });
    }
    if !config.dpi_scale.is_finite() || config.dpi_scale <= 0.0 {
        return Err(TestEnvError::InvalidValue {
            field: "dpi_scale",
            value: config.dpi_scale.to_string(),
        });
    }
    if config.locale.trim().is_empty() {
        return Err(TestEnvError::InvalidValue {
            field: "locale",
            value: config.locale.clone(),
        });
    }

    let font_resolved_source = resolve_font_source(&config.font_source)?;

    Ok(ResolvedTestEnv {
        theme: config.theme,
        font_size_px: config.font_size_px,
        dpi_scale: config.dpi_scale,
        locale: config.locale.trim().to_string(),
        reduced_motion: config.reduced_motion,
        virtual_origin_ms: config.virtual_origin_ms,
        font_source: config.font_source.clone(),
        font_resolved_source,
    })
}

fn resolve_font_source(source: &FontSource) -> Result<String, TestEnvError> {
    match source {
        FontSource::Builtin { name } => {
            if BUILTIN_FONTS.contains(&name.as_str()) {
                Ok(format!("builtin:{name}"))
            } else {
                Err(TestEnvError::MissingFont {
                    spec: source.to_spec(),
                })
            }
        }
        FontSource::File { path } => {
            if is_existing_file(path) {
                let resolved = fs::canonicalize(path).unwrap_or_else(|_| path.clone());
                Ok(resolved.display().to_string())
            } else {
                Err(TestEnvError::MissingFont {
                    spec: source.to_spec(),
                })
            }
        }
    }
}

fn is_existing_file(path: &Path) -> bool {
    path.is_file()
}

fn quote_arg(value: &str) -> String {
    if value.contains(' ') || value.contains('\'') || value.contains('"') {
        format!("'{}'", value.replace('\'', "'\\''"))
    } else {
        value.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_round_trip_and_layout_invariance() {
        let args = vec![
            "--theme".to_string(),
            "high-contrast".to_string(),
            "--font-size".to_string(),
            "16".to_string(),
            "--dpi-scale".to_string(),
            "2.0".to_string(),
            "--locale".to_string(),
            "zh-CN".to_string(),
            "--reduced-motion".to_string(),
            "true".to_string(),
            "--virtual-origin-ms".to_string(),
            "12345".to_string(),
            "--font".to_string(),
            "builtin:mono".to_string(),
        ];

        let cfg = TestEnvConfig::from_cli_args(&args).unwrap();
        let resolved_a = resolve_test_env(&cfg).unwrap();
        let manifest = resolved_a.to_manifest_text();

        // Parse back from manifest without font_resolved_source line.
        let input_manifest: String = manifest
            .lines()
            .filter(|l| !l.starts_with("font_resolved_source="))
            .collect::<Vec<_>>()
            .join("\n");
        let reparsed = TestEnvConfig::parse_manifest(&input_manifest).unwrap();
        let resolved_b = resolve_test_env(&reparsed).unwrap();

        assert_eq!(resolved_a, resolved_b);
        assert_eq!(resolved_a.initial_line_height_px(), 40);
        assert_eq!(resolved_b.initial_line_height_px(), 40);
        assert_eq!(resolved_a.font_resolved_source, "builtin:mono");
        assert_eq!(resolved_a.virtual_origin_ms, 12345);
    }

    #[test]
    fn missing_font_fails_with_reproduce_command() {
        let cfg = TestEnvConfig {
            font_source: FontSource::File {
                path: PathBuf::from("/nonexistent/ravomio-missing-font.ttf"),
            },
            ..TestEnvConfig::default()
        };

        let err = resolve_test_env(&cfg).unwrap_err();
        assert_eq!(
            err,
            TestEnvError::MissingFont {
                spec: "/nonexistent/ravomio-missing-font.ttf".to_string(),
            }
        );

        let report = err.format_failure_report(&cfg, "mio sim");
        assert!(report.contains("required font not found"));
        assert!(report.contains("reproduce: mio sim --theme dark --font-size 14"));
        assert!(report.contains("--font /nonexistent/ravomio-missing-font.ttf"));
    }

    #[test]
    fn unknown_builtin_font_fails() {
        let cfg = TestEnvConfig {
            font_source: FontSource::Builtin {
                name: "not-bundled".to_string(),
            },
            ..TestEnvConfig::default()
        };

        let err = resolve_test_env(&cfg).unwrap_err();
        assert_eq!(
            err,
            TestEnvError::MissingFont {
                spec: "builtin:not-bundled".to_string(),
            }
        );
    }
}
