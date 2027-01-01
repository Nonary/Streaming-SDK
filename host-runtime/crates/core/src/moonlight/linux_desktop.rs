//! A worker may supply a private pair of native SDK providers. Keep the
//! factories together so reopen cannot switch back to the console.
use super::{Mode, extensions::Bindings};
use crate::{Error, Pairing, capture::VirtualFrame};
use std::sync::Arc;
use streaming_host_sdk::{
    interfaces::Requirement,
    logging::Logger,
    stream::{CaptureProvider, InputProvider, ProviderResult},
};
use streaming_host_services::stream_layers::{CaptureLayer, InputLayer, LayerError, VideoLayer};

type Capture = dyn Fn(
        Logger,
        Bindings,
        &VideoLayer<VirtualFrame, VirtualFrame>,
        Mode,
        Option<super::local::Editor>,
    ) -> Result<CaptureLayer<VirtualFrame>, LayerError>
    + Send
    + Sync;
type Input = dyn Fn(Logger, Bindings) -> Result<InputLayer, LayerError> + Send + Sync;

#[derive(Clone)]
pub(super) struct Desktop {
    owner: &'static str,
    pub capture: Arc<Capture>,
    pub input: Arc<Input>,
}

impl Pairing {
    /// The trusted loader selects one capture/input pair per worker. Filters
    /// use stream hooks and do not claim either backend.
    pub fn register_linux_desktop<C, I>(
        &mut self,
        owner: &'static str,
        open_capture: fn(Logger, u32, u32, u32) -> ProviderResult<C>,
        open_input: fn(Logger) -> ProviderResult<I>,
    ) -> Result<(), Error>
    where
        C: CaptureProvider<Frame = VirtualFrame> + 'static,
        I: InputProvider + 'static,
    {
        // Check both claims before changing either factory, even on a repeat
        // registration by the selected module.
        let conflict = if Requirement::new(owner, 1, 0).validate().is_err() {
            Some("Invalid desktop provider identity".to_owned())
        } else {
            self.extensions.linux_desktop.as_ref().map(|selected| {
                format!(
                    "{} already selected for private capture and input (requested by {owner})",
                    selected.owner
                )
            })
        };
        if let Some(reason) = conflict {
            let _ = self.protocol.logger.log_warning(
                "Desktop provider registration failed",
                &reason,
                "No providers were installed. Existing desktop routes are unchanged.",
            );
            return Err(reason.into());
        }
        self.extensions.linux_desktop = Some(Desktop {
            owner,
            capture: Arc::new(move |logger, hooks, video, mode, editor| {
                CaptureLayer::start_with_context(
                    logger,
                    move |ctx| {
                        let mut provider =
                            open_capture(ctx.logger().clone(), mode.width, mode.height, mode.fps)?;
                        if let Some(editor) = editor {
                            editor.install(&mut provider);
                        }
                        Ok(hooks.capture(&ctx).wrap(provider))
                    },
                    video,
                )
            }),
            input: Arc::new(move |logger, hooks| {
                InputLayer::start_with_context(logger, move |ctx| {
                    let provider = open_input(ctx.logger().clone())?;
                    let (apply, feedback) = hooks.input(&ctx);
                    Ok(feedback.wrap(apply.wrap(provider)))
                })
            }),
        });
        Ok(())
    }
}
