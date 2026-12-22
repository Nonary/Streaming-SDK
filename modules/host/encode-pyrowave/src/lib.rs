//! PyroWave codec provider for Vibeshine. The loader path comes from trusted
//! startup configuration or the installed bundle. A probe verifies coded output before admission.

use std::path::PathBuf;
use vibeshine_sdk::encoder::{EncoderError, EncoderErrorKind};
use vibeshine_sdk::{
    encoder::{EncoderCandidate, EncoderConfig, EncoderProvider, EncoderResult, EncoderSession},
    lifecycle::ProviderContext,
};

#[cfg(any(target_os = "windows", test))]
mod color_policy;
#[cfg(any(target_os = "linux", target_os = "windows"))]
mod framing;
#[cfg(any(target_os = "linux", target_os = "windows"))]
mod hdr_outcome;
#[cfg(any(target_os = "linux", target_os = "windows"))]
mod input;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(any(target_os = "linux", target_os = "windows"))]
mod native;
#[cfg(any(target_os = "linux", target_os = "windows"))]
mod session;
#[cfg(target_os = "windows")]
mod windows;
#[cfg(any(target_os = "windows", test))]
#[path = "windows/adapter.rs"]
mod windows_adapter;

pub struct PyroWaveProvider {
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    path: Result<PathBuf, (EncoderErrorKind, &'static str)>,
}

impl PyroWaveProvider {
    pub const CANDIDATE: &str = "pyrowave";

    /// Supply a library from trusted local startup configuration.
    pub fn new(path: PathBuf) -> Self {
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        return Self { path: Ok(path) };
        #[cfg(not(any(target_os = "linux", target_os = "windows")))]
        {
            drop(path);
            Self {}
        }
    }

    /// Resolve the same trusted library for capability probing and stream startup.
    pub fn installed_library() -> Result<PathBuf, &'static str> {
        Self::resolve_library().map_err(|(_, reason)| reason)
    }

    /// Retain the candidate in the host inventory even when its installed
    /// runtime could not be located. Only a compatible probe reports it.
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    pub fn installed() -> Self {
        Self {
            path: Self::resolve_library(),
        }
    }

    fn resolve_library() -> Result<PathBuf, (EncoderErrorKind, &'static str)> {
        #[cfg(target_os = "linux")]
        use EncoderErrorKind::Interrupted;
        use EncoderErrorKind::Unsupported;
        if !cfg!(any(target_os = "linux", target_os = "windows")) {
            return Err((Unsupported, "PyroWave is unsupported on this platform"));
        }
        if let Some(path) = std::env::var_os("VIBESHINE_PYROWAVE_LIBRARY")
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
        {
            return if path.is_absolute() {
                Self::inspect_library(path)
            } else {
                Err((
                    Unsupported,
                    "The trusted PyroWave library path is not absolute",
                ))
            };
        }

        #[cfg(target_os = "linux")]
        {
            let executable = std::env::current_exe().map_err(|_| {
                (
                    Interrupted,
                    "The Amaterasu executable location is unavailable",
                )
            })?;
            let directory = executable.parent().ok_or((
                Interrupted,
                "The Amaterasu executable directory is unavailable",
            ))?;
            Self::inspect_library(directory.join("pyrowave/libpyrowave-shared.so.1.0.0"))
        }
        #[cfg(not(target_os = "linux"))]
        Err((
            EncoderErrorKind::Unavailable,
            "The trusted PyroWave native library is not installed",
        ))
    }

    fn inspect_library(path: PathBuf) -> Result<PathBuf, (EncoderErrorKind, &'static str)> {
        use EncoderErrorKind::{Interrupted, Unavailable};
        match path.metadata() {
            Ok(file) if file.is_file() => Ok(path),
            Ok(_) => Err((
                Unavailable,
                "The trusted PyroWave path does not identify a library file",
            )),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Err((
                Unavailable,
                "The trusted PyroWave native library is not installed",
            )),
            Err(_) => Err((
                Interrupted,
                "The trusted PyroWave library could not be inspected",
            )),
        }
    }

    fn create(
        &self,
        candidate: &str,
        config: &EncoderConfig,
        context: &ProviderContext,
        operation: &str,
    ) -> EncoderResult<Box<dyn EncoderSession>> {
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        let result = session::check_candidate(candidate).and_then(|()| {
            let path = self
                .path
                .as_ref()
                .map_err(|&(kind, cause)| EncoderError::new(kind, cause))?;
            let mut session = session::Session::open(path, config, context)?;
            if operation == "pyrowave.probe"
                && let Err(error) = session.verify()
            {
                context.defer_cleanup(move || session.cleanup());
                return Err(error);
            }
            Ok(Box::new(session) as Box<dyn EncoderSession>)
        });
        #[cfg(not(any(target_os = "linux", target_os = "windows")))]
        let result = {
            let _ = (candidate, config);
            Err(EncoderError::new(
                EncoderErrorKind::Unsupported,
                "The PyroWave provider is unavailable on this platform",
            ))
        };
        result.inspect_err(|error| {
            error.warn(
                context.logger(),
                operation,
                "Could not use the PyroWave encoder",
                "This encoder attempt ends. The host can evaluate other routes for the negotiated format.",
            );
        })
    }
}

impl EncoderProvider for PyroWaveProvider {
    fn enumerate(&self) -> EncoderResult<Vec<EncoderCandidate>> {
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        return Ok(vec![session::candidate()]);
        #[cfg(not(any(target_os = "linux", target_os = "windows")))]
        Ok(Vec::new())
    }

    fn probe(
        &self,
        candidate: &str,
        config: &EncoderConfig,
        context: &ProviderContext,
    ) -> EncoderResult<()> {
        let mut session = self.create(candidate, config, context, "pyrowave.probe")?;
        // The host receives the probe result before the GPU owner retires.
        context.defer_cleanup(move || session.cleanup());
        Ok(())
    }

    fn open(
        &self,
        candidate: &str,
        config: &EncoderConfig,
        context: &ProviderContext,
    ) -> EncoderResult<Box<dyn EncoderSession>> {
        self.create(candidate, config, context, "pyrowave.open")
    }
}

#[cfg(all(test, any(target_os = "windows", target_os = "linux")))]
mod tests {
    use super::*;
    use vibeshine_sdk::{
        encoder::{Codec, FrameKind, FrameRate, PixelFormat},
        lifecycle::ProviderScope,
        logging::{Diagnostic, Logger},
    };

    #[test]
    fn library_resolution_checks_the_file_before_loading_a_compatible_route() {
        let file = std::env::current_exe().unwrap();
        let dir = file.parent().unwrap();
        assert_eq!(
            PyroWaveProvider::inspect_library(file.clone()).unwrap(),
            file
        );
        for path in [dir.to_owned(), dir.join("missing-pyrowave-test-library")] {
            let (kind, cause) = PyroWaveProvider::inspect_library(path).unwrap_err();
            assert_eq!(kind, EncoderErrorKind::Unavailable);
            assert!(!cause.contains(&*dir.to_string_lossy()));
        }
    }

    #[test]
    fn an_unresolved_runtime_reports_the_named_candidate_and_preserves_the_probe_error() {
        let (send, receive) = std::sync::mpsc::channel();
        let scope = ProviderScope::new(Logger::with_diagnostics(move |event| {
            if let Diagnostic::Warning(warning) = event {
                send.send(warning.clone()).unwrap();
            }
            Err(std::io::ErrorKind::BrokenPipe.into())
        }));
        let config = EncoderConfig::new(
            Codec::PyroWave,
            128,
            128,
            FrameRate {
                numerator: 60,
                denominator: 1,
            },
            40_000_000,
            FrameKind::Cpu(PixelFormat::Bgra8),
        );
        for kind in [EncoderErrorKind::Interrupted, EncoderErrorKind::Unavailable] {
            let provider = PyroWaveProvider {
                path: Err((kind, "The runtime lookup failed")),
            };
            let candidates = provider.enumerate().unwrap();
            assert_eq!(candidates.len(), 1);
            let error = provider
                .probe(&candidates[0].id, &config, &scope.context())
                .unwrap_err();
            assert_eq!(error.kind(), kind);
            let warning = receive.try_recv().unwrap();
            assert_eq!(warning.operation, "pyrowave.probe");
            assert_eq!(warning.reason, error.reason());
        }
    }
}
