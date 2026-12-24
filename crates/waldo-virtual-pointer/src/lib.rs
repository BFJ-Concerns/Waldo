//! Wayland virtual-pointer execution with held-button containment.

use std::{
    collections::BTreeSet,
    sync::Mutex,
    thread,
    time::{Duration, Instant},
};

use waldo_action::{ActionExecution, ActionExecutionFailure, ActionExecutor, input_event_time_ms};
use waldo_controller::ExecutionToken;
use waldo_endpoints::{
    DesktopEndpoints,
    wayland_wait::{bind_global, roundtrip, update_globals},
};
use waldo_niri::NiriInspector;
use waldo_protocol::{
    Action, ActionRoute, InputState, LogicalPoint, MAX_ACTION_DURATION_MS, OutputTransform,
    PointerButton, ProtocolError,
};
use wayland_client::{
    Connection, Dispatch, EventQueue, QueueHandle,
    globals::Global,
    protocol::{
        wl_output,
        wl_pointer::{Axis, ButtonState},
        wl_registry,
    },
};
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1,
    zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1,
};

const WAYLAND_TIMEOUT: Duration = Duration::from_secs(1);
const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const BTN_MIDDLE: u32 = 0x112;
const BTN_SIDE: u32 = 0x113;
const BTN_EXTRA: u32 = 0x114;
const PATH_STEP: Duration = Duration::from_millis(8);
/// Conservative supported magnitude for Wayland signed 24.8 arguments.
const MAX_FIXED_MAGNITUDE: f64 = 8_388_607.0;
/// The first wl_output version that reports output names, which every
/// output lookup here depends on.
const OUTPUT_NAME_VERSION: u32 = 4;

/// Executes Waldo pointer actions through the compositor's virtual-pointer protocol.
pub struct VirtualPointerExecutor {
    endpoints: DesktopEndpoints,
    state: Mutex<Option<PointerState>>,
}

impl VirtualPointerExecutor {
    /// Initialises the Wayland device so capability reporting reflects reality.
    pub fn initialise(endpoints: DesktopEndpoints) -> Result<Self, ProtocolError> {
        let state = PointerState::connect(&endpoints)?;
        Ok(Self {
            endpoints,
            state: Mutex::new(Some(state)),
        })
    }

    fn with_state<T>(
        &self,
        operation: impl FnOnce(&mut PointerState) -> Result<T, ActionExecutionFailure>,
    ) -> Result<T, ActionExecutionFailure> {
        let mut guard = self.state.lock().map_err(|_| {
            ActionExecutionFailure::not_executed(ProtocolError::backend_failure(
                "virtual-pointer state lock is poisoned",
                false,
            ))
        })?;
        if guard.is_none() {
            *guard = Some(
                PointerState::connect(&self.endpoints)
                    .map_err(ActionExecutionFailure::not_executed)?,
            );
        }
        let state = guard.as_mut().expect("pointer state was initialised");
        let result = operation(state);
        if matches!(result, Err(ActionExecutionFailure::Indeterminate { .. }))
            && state.held_buttons.is_empty()
        {
            // Keep any held buttons with their device for lease cleanup.
            guard.take();
        }
        result
    }
}

impl ActionExecutor for VirtualPointerExecutor {
    fn execute(
        &self,
        action: &Action,
        cancellation: &ExecutionToken,
    ) -> Result<ActionExecution, ActionExecutionFailure> {
        if cancellation.is_cancelled() {
            return Err(ActionExecutionFailure::not_executed(cancelled()));
        }
        self.with_state(|state| state.execute(&self.endpoints, action, cancellation))?;
        Ok(ActionRoute::VirtualPointer.into())
    }

    fn supports(&self, route: ActionRoute) -> bool {
        route == ActionRoute::VirtualPointer
    }

    fn release_all(&self) -> Option<String> {
        // A poisoned lock still holds the device and its buttons.
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut state = guard.take()?;
        state.release_held().err().map(|error| {
            format!(
                "virtual-pointer release did not complete, so buttons may still be held: {error}"
            )
        })
    }
}

struct PointerState {
    connection: Connection,
    wayland_state: WaylandState,
    queue: EventQueue<WaylandState>,
    manager: ZwlrVirtualPointerManagerV1,
    pointer: ZwlrVirtualPointerV1,
    pointer_output: Option<String>,
    outputs: Vec<OutputRecord>,
    held_buttons: BTreeSet<u32>,
}

impl PointerState {
    fn connect(endpoints: &DesktopEndpoints) -> Result<Self, ProtocolError> {
        let deadline = Instant::now() + WAYLAND_TIMEOUT;
        let connection = endpoints.connect_wayland_until(deadline).map_err(|error| {
            ProtocolError::backend_failure(format!("connect to Wayland: {error}"), true)
        })?;
        Self::connect_on(connection, deadline)
    }

    fn connect_on(connection: Connection, deadline: Instant) -> Result<Self, ProtocolError> {
        let mut queue = connection.new_event_queue();
        let qh = queue.handle();
        let registry = connection.display().get_registry(&qh, ());
        let mut wayland_state = WaylandState::default();
        roundtrip(&connection, &mut queue, &mut wayland_state, deadline).map_err(|error| {
            ProtocolError::backend_failure(format!("read Wayland globals: {error}"), true)
        })?;
        // Version 2 is the first that can bind a pointer to an output.
        let manager: ZwlrVirtualPointerManagerV1 =
            bind_global(&registry, &wayland_state.globals, &qh, 2..=2).map_err(|error| {
                ProtocolError::backend_failure(
                    format!("bind virtual-pointer manager version 2: {error}"),
                    false,
                )
            })?;
        let mut too_old = None;
        for global in wayland_state
            .globals
            .iter()
            .filter(|global| global.interface == "wl_output")
        {
            if global.version < OUTPUT_NAME_VERSION {
                too_old = Some(global.version);
                continue;
            }
            let output = registry.bind::<wl_output::WlOutput, _, _>(
                global.name,
                OUTPUT_NAME_VERSION,
                &qh,
                (),
            );
            wayland_state.outputs.push(OutputRecord {
                output,
                global: global.name,
                name: None,
            });
        }
        if let Some(version) = too_old {
            return Err(ProtocolError::backend_failure(
                format!(
                    "the compositor offers wl_output version {version}; the virtual pointer needs version {OUTPUT_NAME_VERSION} for output names"
                ),
                false,
            ));
        }
        roundtrip(&connection, &mut queue, &mut wayland_state, deadline).map_err(|error| {
            ProtocolError::backend_failure(format!("read Wayland output names: {error}"), true)
        })?;
        let pointer = manager.create_virtual_pointer(None, &qh, ());
        connection.flush().map_err(|error| {
            ProtocolError::backend_failure(format!("create virtual pointer: {error}"), true)
        })?;
        let outputs = std::mem::take(&mut wayland_state.outputs);
        Ok(Self {
            connection,
            wayland_state,
            queue,
            manager,
            pointer,
            pointer_output: None,
            outputs,
            held_buttons: BTreeSet::new(),
        })
    }

    fn execute(
        &mut self,
        endpoints: &DesktopEndpoints,
        action: &Action,
        cancellation: &ExecutionToken,
    ) -> Result<(), ActionExecutionFailure> {
        if !matches!(
            action,
            Action::PointerButton {
                state: InputState::Released,
                ..
            }
        ) {
            self.refresh_output_inventory(endpoints)?;
        }
        let prepared = PreparedAction::from_action(action, endpoints)
            .map_err(ActionExecutionFailure::not_executed)?;
        cancelled_before_dispatch(cancellation)?;
        self.dispatch(prepared, cancellation)
    }

    fn dispatch(
        &mut self,
        prepared: PreparedAction,
        cancellation: &ExecutionToken,
    ) -> Result<(), ActionExecutionFailure> {
        match prepared {
            PreparedAction::MoveAbsolute(point) => self.send_absolute(&point)?,
            PreparedAction::MoveRelative { x, y } => {
                self.pointer.motion(input_event_time_ms(), x, y);
                self.pointer.frame();
            }
            PreparedAction::Button { button, state } => match state {
                InputState::Pressed => self.press_button(button),
                InputState::Released => {
                    self.send_button(button_code(button), ButtonState::Released);
                    return self.confirm_button_release(button);
                }
            },
            PreparedAction::Click {
                point,
                button,
                count,
            } => {
                self.send_absolute(&point)?;
                for _ in 0..count {
                    self.press_button(button);
                    self.send_button(button_code(button), ButtonState::Released);
                }
                return self.confirm_button_release(button);
            }
            PreparedAction::Drag {
                points,
                button,
                delay,
            } => {
                let first = points.first().expect("prepared drag is non-empty");
                require_path_output(Some(&first.output), &points)?;
                self.send_absolute(first)?;
                self.press_button(button);
                self.flush_dispatched("start virtual-pointer drag")?;
                let result = self.follow_prepared_path(&points[1..], delay, cancellation, true);
                self.send_button(button_code(button), ButtonState::Released);
                self.confirm_button_release(button)?;
                return result;
            }
            PreparedAction::Path { points, delay } => {
                if !self.held_buttons.is_empty() {
                    require_path_output(self.pointer_output.as_deref(), &points)?;
                }
                self.follow_prepared_path(&points, delay, cancellation, false)?;
                return Ok(());
            }
            PreparedAction::Scroll { x, y } => {
                let time = input_event_time_ms();
                if x != 0.0 {
                    self.pointer.axis(time, Axis::HorizontalScroll, x);
                }
                if y != 0.0 {
                    self.pointer.axis(time, Axis::VerticalScroll, y);
                }
                self.pointer.frame();
            }
        }
        self.flush_dispatched("flush virtual-pointer action")?;
        self.queue
            .dispatch_pending(&mut self.wayland_state)
            .map_err(|error| {
                ActionExecutionFailure::indeterminate(
                    ActionRoute::VirtualPointer,
                    ProtocolError::backend_failure(
                        format!("dispatch virtual-pointer protocol state: {error}"),
                        true,
                    ),
                )
            })?;
        Ok(())
    }

    fn refresh_output_inventory(
        &mut self,
        endpoints: &DesktopEndpoints,
    ) -> Result<(), ActionExecutionFailure> {
        if self.output_globals_unchanged(Instant::now() + WAYLAND_TIMEOUT)? {
            return Ok(());
        }
        if !self.held_buttons.is_empty() {
            return Err(ActionExecutionFailure::not_executed(
                ProtocolError::backend_failure(
                    "output topology changed while a pointer button was held; release the button before moving the pointer again",
                    true,
                ),
            ));
        }

        *self = Self::connect(endpoints).map_err(ActionExecutionFailure::not_executed)?;
        Ok(())
    }

    /// Compare registry identities so a removed and re-added output with the
    /// same name cannot reuse the old device binding.
    fn output_globals_unchanged(
        &mut self,
        deadline: Instant,
    ) -> Result<bool, ActionExecutionFailure> {
        roundtrip(
            &self.connection,
            &mut self.queue,
            &mut self.wayland_state,
            deadline,
        )
        .map_err(|error| {
            ActionExecutionFailure::indeterminate(
                ActionRoute::VirtualPointer,
                ProtocolError::backend_failure(
                    format!("read Wayland output changes: {error}"),
                    true,
                ),
            )
        })?;
        let known = self
            .outputs
            .iter()
            .map(|output| output.global)
            .collect::<BTreeSet<_>>();
        let live = self
            .wayland_state
            .globals
            .iter()
            .filter(|global| global.interface == "wl_output")
            .map(|global| global.name)
            .collect::<BTreeSet<_>>();
        Ok(known == live)
    }

    fn send_absolute(&mut self, point: &PreparedPoint) -> Result<(), ActionExecutionFailure> {
        self.select_output(&point.output)?;
        self.pointer.motion_absolute(
            input_event_time_ms(),
            point.x,
            point.y,
            point.width,
            point.height,
        );
        self.pointer.frame();
        Ok(())
    }

    fn select_output(&mut self, output_name: &str) -> Result<(), ActionExecutionFailure> {
        if self.pointer_output.as_deref() == Some(output_name) {
            return Ok(());
        }
        if !self.held_buttons.is_empty() {
            return Err(cross_output_drag());
        }
        let output = self
            .outputs
            .iter()
            .find(|output| output.name.as_deref() == Some(output_name))
            .map(|output| output.output.clone())
            .ok_or_else(|| {
                ActionExecutionFailure::not_executed(ProtocolError::backend_failure(
                    format!("Wayland output {output_name} is no longer available"),
                    true,
                ))
            })?;
        self.pointer.destroy();
        self.pointer = self.manager.create_virtual_pointer_with_output(
            None,
            Some(&output),
            &self.queue.handle(),
            (),
        );
        self.pointer_output = Some(output_name.to_owned());
        Ok(())
    }

    fn send_button(&self, code: u32, state: ButtonState) {
        self.pointer.button(input_event_time_ms(), code, state);
        self.pointer.frame();
    }

    fn press_button(&mut self, button: PointerButton) {
        let code = button_code(button);
        self.held_buttons.insert(code);
        self.send_button(code, ButtonState::Pressed);
    }

    fn confirm_button_release(
        &mut self,
        button: PointerButton,
    ) -> Result<(), ActionExecutionFailure> {
        self.confirm_dispatch().map_err(|error| {
            ActionExecutionFailure::indeterminate(
                ActionRoute::VirtualPointer,
                ProtocolError::backend_failure(
                    format!("confirm virtual-pointer release: {error}"),
                    true,
                ),
            )
        })?;
        self.held_buttons.remove(&button_code(button));
        Ok(())
    }

    fn confirm_dispatch(&mut self) -> std::io::Result<()> {
        roundtrip(
            &self.connection,
            &mut self.queue,
            &mut self.wayland_state,
            Instant::now() + WAYLAND_TIMEOUT,
        )
    }

    fn release_held(&mut self) -> std::io::Result<()> {
        if self.held_buttons.is_empty() {
            return Ok(());
        }
        for code in std::mem::take(&mut self.held_buttons) {
            self.send_button(code, ButtonState::Released);
        }
        // A flush alone leaves requests unread if the connection closes
        // before the compositor services it.
        self.confirm_dispatch()
    }

    fn follow_prepared_path(
        &mut self,
        points: &[PreparedPoint],
        delay: Duration,
        cancellation: &ExecutionToken,
        already_dispatched: bool,
    ) -> Result<(), ActionExecutionFailure> {
        let mut dispatched = already_dispatched;
        for (index, point) in points.iter().enumerate() {
            cancellation_boundary(cancellation, dispatched)?;
            if index > 0 || already_dispatched {
                sleep_cancellable(delay, cancellation, dispatched)?;
            }
            self.send_absolute(point)?;
            self.flush_dispatched("flush virtual-pointer path")?;
            dispatched = true;
        }
        Ok(())
    }

    fn flush_dispatched(&self, context: &str) -> Result<(), ActionExecutionFailure> {
        self.connection.flush().map_err(|error| {
            ActionExecutionFailure::indeterminate(
                ActionRoute::VirtualPointer,
                ProtocolError::backend_failure(format!("{context}: {error}"), true),
            )
        })
    }
}

enum PreparedAction {
    MoveAbsolute(PreparedPoint),
    MoveRelative {
        x: f64,
        y: f64,
    },
    Button {
        button: PointerButton,
        state: InputState,
    },
    Click {
        point: PreparedPoint,
        button: PointerButton,
        count: u8,
    },
    Drag {
        points: Vec<PreparedPoint>,
        button: PointerButton,
        delay: Duration,
    },
    Path {
        points: Vec<PreparedPoint>,
        delay: Duration,
    },
    Scroll {
        x: f64,
        y: f64,
    },
}

/// Checks pointer arguments that are invalid on any desktop layout.
pub fn validate_action_shape(action: &Action) -> Result<(), ProtocolError> {
    match action {
        Action::PointerClick { count: 0, .. } => Err(ProtocolError::invalid_request(
            "pointer click count must be greater than zero",
        )),
        Action::PointerPath { points, .. } if points.is_empty() => Err(
            ProtocolError::invalid_request("pointer path must contain at least one point"),
        ),
        Action::PointerDrag { duration_ms, .. } | Action::PointerPath { duration_ms, .. }
            if *duration_ms > MAX_ACTION_DURATION_MS =>
        {
            Err(ProtocolError::invalid_request(format!(
                "pointer action duration must be at most {MAX_ACTION_DURATION_MS} milliseconds"
            )))
        }
        Action::PointerMoveRelative { delta } => {
            wire_fixed(delta.x, "relative pointer x")?;
            wire_fixed(delta.y, "relative pointer y")
        }
        Action::Scroll { delta } => {
            wire_fixed(delta.x, "horizontal scroll")?;
            wire_fixed(delta.y, "vertical scroll")
        }
        _ => Ok(()),
    }
}

impl PreparedAction {
    fn from_action(action: &Action, endpoints: &DesktopEndpoints) -> Result<Self, ProtocolError> {
        validate_action_shape(action)?;
        match action {
            Action::PointerMoveAbsolute { position } => {
                let point = PreparedPoint::new(*position, &DesktopGeometry::inspect(endpoints)?)?;
                Ok(Self::MoveAbsolute(point))
            }
            Action::PointerMoveRelative { delta } => Ok(Self::MoveRelative {
                x: delta.x,
                y: delta.y,
            }),
            Action::PointerButton { button, state } => Ok(Self::Button {
                button: *button,
                state: *state,
            }),
            Action::PointerClick {
                position,
                button,
                count,
            } => {
                let point = PreparedPoint::new(*position, &DesktopGeometry::inspect(endpoints)?)?;
                Ok(Self::Click {
                    point,
                    button: *button,
                    count: *count,
                })
            }
            Action::PointerDrag {
                from,
                to,
                button,
                duration_ms,
            } => {
                let geometry = DesktopGeometry::inspect(endpoints)?;
                let steps = (u64::from(*duration_ms).div_ceil(PATH_STEP.as_millis() as u64)).max(1)
                    as usize;
                let mut points = Vec::with_capacity(steps + 1);
                for step in 0..=steps {
                    let progress = step as f64 / steps as f64;
                    points.push(PreparedPoint::new(
                        LogicalPoint {
                            x: from.x + (to.x - from.x) * progress,
                            y: from.y + (to.y - from.y) * progress,
                        },
                        &geometry,
                    )?);
                }
                Ok(Self::Drag {
                    points,
                    button: *button,
                    delay: Duration::from_millis(u64::from(*duration_ms)) / steps as u32,
                })
            }
            Action::PointerPath {
                points,
                duration_ms,
            } => {
                let geometry = DesktopGeometry::inspect(endpoints)?;
                let points = points
                    .iter()
                    .map(|point| PreparedPoint::new(*point, &geometry))
                    .collect::<Result<Vec<_>, _>>()?;
                let segments = points.len().saturating_sub(1).max(1) as u32;
                Ok(Self::Path {
                    points,
                    delay: Duration::from_millis(u64::from(*duration_ms)) / segments,
                })
            }
            Action::Scroll { delta } => Ok(Self::Scroll {
                x: delta.x,
                y: delta.y,
            }),
            _ => Err(ProtocolError::unsupported_capability(
                "this action has no virtual-pointer route",
            )),
        }
    }
}

#[derive(Clone)]
struct PreparedPoint {
    output: String,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

impl PreparedPoint {
    fn new(point: LogicalPoint, geometry: &DesktopGeometry) -> Result<Self, ProtocolError> {
        let output = geometry.output_at(point).ok_or_else(|| {
            ProtocolError::invalid_request(
                "pointer position lies outside every active output in the desktop layout",
            )
        })?;
        let bounds = output.logical_bounds;
        let (width, height) = (bounds.width, bounds.height);
        let (x, y) = (point.x - bounds.origin.x, point.y - bounds.origin.y);
        // Niri applies the output transform to output-bound absolute input.
        // Send its inverse in the untransformed output extent.
        let (x, y, width, height) = match output.transform {
            OutputTransform::Normal => (x, y, width, height),
            OutputTransform::Rotate90 => (y, width - x, height, width),
            OutputTransform::Rotate180 => (width - x, height - y, width, height),
            OutputTransform::Rotate270 => (height - y, x, height, width),
            OutputTransform::Flipped => (width - x, y, width, height),
            OutputTransform::Flipped90 => (y, x, height, width),
            OutputTransform::Flipped180 => (x, height - y, width, height),
            OutputTransform::Flipped270 => (height - y, width - x, height, width),
        };
        let width = extent(width, "output width")?;
        let height = extent(height, "output height")?;
        Ok(Self {
            output: output.name.clone(),
            x: coordinate(x, width, "pointer x")?,
            y: coordinate(y, height, "pointer y")?,
            width,
            height,
        })
    }
}

fn require_path_output(
    output: Option<&str>,
    points: &[PreparedPoint],
) -> Result<(), ActionExecutionFailure> {
    if points
        .iter()
        .all(|point| Some(point.output.as_str()) == output)
    {
        Ok(())
    } else {
        Err(cross_output_drag())
    }
}

fn cross_output_drag() -> ActionExecutionFailure {
    ActionExecutionFailure::not_executed(ProtocolError::invalid_request(
        "a pointer drag cannot cross an output boundary",
    ))
}

impl Drop for PointerState {
    fn drop(&mut self) {
        let _ = self.release_held();
        self.pointer.destroy();
        let _ = self.connection.flush();
    }
}

#[derive(Default)]
struct WaylandState {
    globals: Vec<Global>,
    outputs: Vec<OutputRecord>,
}

struct OutputRecord {
    output: wl_output::WlOutput,
    /// The registry global the output was bound from; a re-added output gets
    /// a new one even when its name is unchanged.
    global: u32,
    name: Option<String>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _proxy: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _data: &(),
        _connection: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        update_globals(&mut state.globals, event);
    }
}

impl Dispatch<ZwlrVirtualPointerManagerV1, ()> for WaylandState {
    fn event(
        _state: &mut Self,
        _proxy: &ZwlrVirtualPointerManagerV1,
        _event: wayland_protocols_wlr::virtual_pointer::v1::client::zwlr_virtual_pointer_manager_v1::Event,
        _data: &(),
        _connection: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_output::WlOutput, ()> for WaylandState {
    fn event(
        state: &mut Self,
        proxy: &wl_output::WlOutput,
        event: wl_output::Event,
        _data: &(),
        _connection: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Name { name } = event
            && let Some(record) = state.outputs.iter_mut().find(|item| item.output == *proxy)
        {
            record.name = Some(name);
        }
    }
}

impl Dispatch<ZwlrVirtualPointerV1, ()> for WaylandState {
    fn event(
        _state: &mut Self,
        _proxy: &ZwlrVirtualPointerV1,
        _event: wayland_protocols_wlr::virtual_pointer::v1::client::zwlr_virtual_pointer_v1::Event,
        _data: &(),
        _connection: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

struct DesktopGeometry {
    outputs: Vec<waldo_protocol::OutputState>,
}

impl DesktopGeometry {
    fn inspect(endpoints: &DesktopEndpoints) -> Result<Self, ProtocolError> {
        let snapshot = NiriInspector::new(endpoints.clone())
            .inspect(false)
            .map_err(|error| {
                ProtocolError::backend_failure(format!("inspect desktop geometry: {error}"), true)
            })?;
        if snapshot.outputs.is_empty() {
            return Err(ProtocolError::backend_failure(
                "desktop has no active outputs",
                true,
            ));
        }
        Ok(Self {
            outputs: snapshot.outputs,
        })
    }

    fn output_at(&self, point: LogicalPoint) -> Option<&waldo_protocol::OutputState> {
        self.outputs
            .iter()
            .find(|output| output.logical_bounds.contains(point))
    }
}

fn coordinate(value: f64, extent: u32, name: &str) -> Result<u32, ProtocolError> {
    finite(value, name)?;
    if value < 0.0 || value > f64::from(extent) {
        return Err(ProtocolError::invalid_request(format!(
            "{name} lies outside the desktop layout"
        )));
    }
    Ok(value.round() as u32)
}

fn extent(value: f64, name: &str) -> Result<u32, ProtocolError> {
    finite(value, name)?;
    if value <= 0.0 || value > f64::from(u32::MAX) {
        return Err(ProtocolError::invalid_request(format!(
            "{name} cannot be represented by the pointer protocol"
        )));
    }
    Ok(value.ceil() as u32)
}

fn finite(value: f64, name: &str) -> Result<(), ProtocolError> {
    if value.is_finite() {
        Ok(())
    } else {
        Err(ProtocolError::invalid_request(format!(
            "{name} must be finite"
        )))
    }
}

/// Refuses a value a Wayland fixed-point argument cannot carry, which
/// would otherwise be sent as a different, saturated value.
fn wire_fixed(value: f64, name: &str) -> Result<(), ProtocolError> {
    finite(value, name)?;
    if value.abs() > MAX_FIXED_MAGNITUDE {
        return Err(ProtocolError::invalid_request(format!(
            "{name} must be within ±{MAX_FIXED_MAGNITUDE} logical pixels"
        )));
    }
    Ok(())
}

fn button_code(button: PointerButton) -> u32 {
    match button {
        PointerButton::Primary => BTN_LEFT,
        PointerButton::Secondary => BTN_RIGHT,
        PointerButton::Middle => BTN_MIDDLE,
        PointerButton::Back => BTN_SIDE,
        PointerButton::Forward => BTN_EXTRA,
    }
}

fn sleep_cancellable(
    duration: Duration,
    cancellation: &ExecutionToken,
    dispatched: bool,
) -> Result<(), ActionExecutionFailure> {
    let mut remaining = duration;
    while !remaining.is_zero() {
        cancellation_boundary(cancellation, dispatched)?;
        let step = remaining.min(PATH_STEP);
        thread::sleep(step);
        remaining = remaining.saturating_sub(step);
    }
    Ok(())
}

fn cancelled_before_dispatch(cancellation: &ExecutionToken) -> Result<(), ActionExecutionFailure> {
    if cancellation.is_cancelled() {
        Err(ActionExecutionFailure::not_executed(cancelled()))
    } else {
        Ok(())
    }
}

fn cancellation_boundary(
    cancellation: &ExecutionToken,
    dispatched: bool,
) -> Result<(), ActionExecutionFailure> {
    if !cancellation.is_cancelled() {
        return Ok(());
    }
    if dispatched {
        Err(ActionExecutionFailure::indeterminate(
            ActionRoute::VirtualPointer,
            ProtocolError::cancelled("the pointer action was cancelled after partial dispatch"),
        ))
    } else {
        Err(ActionExecutionFailure::not_executed(cancelled()))
    }
}

fn cancelled() -> ProtocolError {
    ProtocolError::cancelled("the action batch was cancelled before virtual-pointer dispatch")
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        time::{Duration, Instant},
    };

    use waldo_action::ActionExecutor;
    use waldo_endpoints::scripted_compositor::{Request, ScriptedCompositor};

    use super::{DesktopEndpoints, DesktopGeometry, PreparedAction, PreparedPoint, button_code};
    use waldo_protocol::{
        Action, InputState, LogicalPoint, LogicalRect, OutputId, OutputState, OutputTransform,
        PointerButton,
    };

    #[test]
    fn setup_times_out_when_the_compositor_keeps_the_socket_open() {
        use std::{
            os::unix::net::UnixStream,
            time::{Duration, Instant},
        };

        let (client, silent_peer) = UnixStream::pair().unwrap();
        let connection = super::Connection::from_socket(client).unwrap();
        let (finished, hold_open) = std::sync::mpsc::channel::<()>();
        let peer = std::thread::spawn(move || {
            let _ = hold_open.recv_timeout(Duration::from_secs(2));
            drop(silent_peer);
        });
        let deadline = Instant::now() + Duration::from_millis(40);
        let error = super::PointerState::connect_on(connection, deadline)
            .err()
            .unwrap();
        drop(finished);
        peer.join().unwrap();
        assert!(error.message.contains("read Wayland globals"), "{error:?}");
        assert!(
            error.message.contains("reply deadline elapsed"),
            "{error:?}"
        );
    }

    /// Answers the pointer's first round trip with a manager and one
    /// output, at `answer_at`, and then its output names where
    /// `name_outputs` is set. Returns the client's registry object and,
    /// where the outputs were named, its manager's.
    fn answer_setup(
        compositor: &mut waldo_endpoints::scripted_compositor::ScriptedCompositor,
        name_outputs: bool,
        answer_at: std::time::Instant,
    ) -> (u32, Option<u32>) {
        use std::time::Instant;
        use waldo_endpoints::scripted_compositor::push_string;

        let registry = compositor.read_until_sync().unwrap();
        let id = registry.registry().unwrap();
        compositor
            .global(id, 1, "zwlr_virtual_pointer_manager_v1", 2)
            .unwrap();
        compositor.global(id, 2, "wl_output", 4).unwrap();
        std::thread::sleep(answer_at.saturating_duration_since(Instant::now()));
        compositor.done(&registry).unwrap();
        let mut manager = None;
        if name_outputs {
            let bound = compositor.read_until_sync().unwrap();
            manager = bound.bound("zwlr_virtual_pointer_manager_v1");
            for output in bound.all_bound("wl_output") {
                let mut name = Vec::new();
                push_string(&mut name, "WL-1");
                compositor.event(output, 4, &name).unwrap();
            }
            compositor.done(&bound).unwrap();
        }
        (id, manager)
    }

    /// `zwlr_virtual_pointer_v1` requests.
    const MOTION: u16 = 0;
    const MOTION_ABSOLUTE: u16 = 1;
    const BUTTON: u16 = 2;

    /// An executor whose pointer is bound to the output WL-1 of a compositor
    /// that records what it is sent.
    struct RecordedPointer {
        executor: super::VirtualPointerExecutor,
        compositor: ScriptedCompositor,
        registry: u32,
        answering: Arc<AtomicBool>,
        recorder: std::thread::JoinHandle<Vec<Request>>,
        controller: waldo_controller::Controller,
        token: super::ExecutionToken,
    }

    impl RecordedPointer {
        fn holding_primary() -> Self {
            let (connection, mut compositor) =
                ScriptedCompositor::pair(Duration::from_secs(30)).unwrap();
            let sender = compositor.try_clone().unwrap();
            let answering = Arc::new(AtomicBool::new(true));
            let still_answering = Arc::clone(&answering);
            let (registry_tx, registry_rx) = std::sync::mpsc::channel();
            let recorder = std::thread::spawn(move || {
                let (registry, manager) = answer_setup(&mut compositor, true, Instant::now());
                registry_tx.send(registry).unwrap();
                let mut sent = Vec::new();
                // The client closing its end ends the record.
                while let Ok(request) = compositor.read_request() {
                    if request.object == 1 && request.opcode == 0 {
                        if still_answering.load(Ordering::SeqCst) {
                            compositor
                                .event(request.word(0), 0, &0u32.to_ne_bytes())
                                .unwrap();
                        }
                    } else if Some(request.object) != manager {
                        sent.push(request);
                    }
                }
                sent
            });
            let state = super::PointerState::connect_on(
                connection,
                Instant::now() + Duration::from_secs(30),
            )
            .unwrap();
            let mut controller = waldo_controller::Controller::new(Duration::from_secs(30));
            let owner = controller.connect();
            let token = controller
                .begin_execution(controller.live_desktop(), owner, Duration::ZERO)
                .unwrap()
                .cancellation()
                .clone();
            let pointer = Self {
                // Nothing listens here, so a new device cannot be opened.
                executor: super::VirtualPointerExecutor {
                    endpoints: DesktopEndpoints::new(
                        "/nonexistent/waldo-pointer-test/wayland-0".into(),
                        "/nonexistent/waldo-pointer-test/niri.sock".into(),
                        String::new(),
                    ),
                    state: std::sync::Mutex::new(Some(state)),
                },
                compositor: sender,
                registry: registry_rx.recv().unwrap(),
                answering,
                recorder,
                controller,
                token,
            };
            pointer
                .dispatch(PreparedAction::MoveAbsolute(point_on("WL-1", 10)))
                .unwrap();
            pointer
                .execute(&primary(InputState::Pressed))
                .expect("press the primary button");
            pointer
        }

        fn execute(&self, action: &Action) -> Result<(), super::ActionExecutionFailure> {
            self.executor.execute(action, &self.token).map(drop)
        }

        /// Dispatches an action already prepared, which leaves Niri's
        /// geometry out of it.
        fn dispatch(&self, prepared: PreparedAction) -> Result<(), super::ActionExecutionFailure> {
            self.executor
                .with_state(|state| state.dispatch(prepared, &self.token))
        }

        /// The motions and buttons the pointer sent before it closed.
        fn finish(self) -> Vec<Sent> {
            drop((self.executor, self.compositor, self.controller));
            self.recorder
                .join()
                .unwrap()
                .iter()
                .filter_map(|request| match request.opcode {
                    MOTION | MOTION_ABSOLUTE => Some(Sent::Motion),
                    BUTTON => Some(Sent::Button {
                        code: request.word(1),
                        pressed: request.word(2) == 1,
                    }),
                    _ => None,
                })
                .collect()
        }
    }

    #[derive(Debug, PartialEq)]
    enum Sent {
        Motion,
        Button { code: u32, pressed: bool },
    }

    const PRESSED: Sent = Sent::Button {
        code: super::BTN_LEFT,
        pressed: true,
    };
    const RELEASED: Sent = Sent::Button {
        code: super::BTN_LEFT,
        pressed: false,
    };

    fn point_on(output: &str, x: u32) -> PreparedPoint {
        PreparedPoint {
            output: output.into(),
            x,
            y: 10,
            width: 100,
            height: 100,
        }
    }

    fn primary(state: InputState) -> Action {
        Action::PointerButton {
            button: PointerButton::Primary,
            state,
        }
    }

    #[test]
    fn a_held_path_that_leaves_the_buttons_output_sends_none_of_its_points() {
        let pointer = RecordedPointer::holding_primary();
        let refused = pointer
            .dispatch(PreparedAction::Path {
                points: vec![point_on("WL-1", 20), point_on("WL-2", 20)],
                delay: Duration::ZERO,
            })
            .unwrap_err();
        assert!(
            matches!(
                &refused,
                super::ActionExecutionFailure::NotExecuted { error }
                    if error.message.contains("cannot cross an output boundary")
            ),
            "{refused:?}"
        );
        pointer
            .dispatch(PreparedAction::Path {
                points: vec![point_on("WL-1", 20), point_on("WL-1", 30)],
                delay: Duration::ZERO,
            })
            .expect("a path on the button's own output goes on");
        assert_eq!(pointer.executor.release_all(), None);
        assert_eq!(
            pointer.finish(),
            [Sent::Motion, PRESSED, Sent::Motion, Sent::Motion, RELEASED]
        );
    }

    #[test]
    fn an_output_change_while_a_button_is_held_refuses_motion_and_lets_the_button_go() {
        for added in [true, false] {
            let mut pointer = RecordedPointer::holding_primary();
            if added {
                pointer
                    .compositor
                    .global(pointer.registry, 9, "wl_output", 4)
                    .unwrap();
            } else {
                // global_remove of the output the pointer is bound to.
                pointer
                    .compositor
                    .event(pointer.registry, 1, &2u32.to_ne_bytes())
                    .unwrap();
            }
            let refused = pointer
                .execute(&Action::PointerMoveRelative {
                    delta: waldo_protocol::LogicalDelta { x: 1.0, y: 0.0 },
                })
                .unwrap_err();
            assert!(
                matches!(
                    &refused,
                    super::ActionExecutionFailure::NotExecuted { error }
                        if error.message.contains("while a pointer button was held")
                ),
                "added {added}: {refused:?}"
            );
            pointer
                .execute(&primary(InputState::Released))
                .unwrap_or_else(|error| panic!("added {added}: the release was lost: {error:?}"));
            assert_eq!(pointer.finish(), [Sent::Motion, PRESSED, RELEASED]);
        }
    }

    #[test]
    fn a_button_is_reported_released_only_once_the_compositor_has_read_it() {
        for answers in [true, false] {
            let pointer = RecordedPointer::holding_primary();
            pointer.answering.store(answers, Ordering::SeqCst);
            let limitation = pointer.executor.release_all();
            if answers {
                assert_eq!(limitation, None);
            } else {
                let limitation = limitation.expect("an unread release was reported done");
                assert!(
                    limitation.contains("buttons may still be held")
                        && limitation.contains("deadline elapsed"),
                    "{limitation}"
                );
            }
            assert_eq!(pointer.finish(), [Sent::Motion, PRESSED, RELEASED]);
        }
    }

    #[test]
    fn output_names_share_the_setup_deadline() {
        use std::time::{Duration, Instant};
        use waldo_endpoints::scripted_compositor::ScriptedCompositor;

        let (connection, mut compositor) =
            ScriptedCompositor::pair(Duration::from_secs(5)).unwrap();
        let (finished, hold_open) = std::sync::mpsc::channel::<()>();
        let started = Instant::now();
        let deadline = started + Duration::from_secs(2);
        // Leave time for both rounds to start, then answer the second
        // after the shared deadline but within a fresh WAYLAND_TIMEOUT.
        let first_reply = started + Duration::from_millis(1500);
        let second_reply = deadline + Duration::from_millis(250);
        let peer = std::thread::spawn(move || {
            use std::sync::mpsc::RecvTimeoutError;
            use waldo_endpoints::scripted_compositor::push_string;

            answer_setup(&mut compositor, false, first_reply);
            let outputs = compositor.read_until_sync().unwrap();
            let output = outputs.bound("wl_output").expect("client bound its output");
            if hold_open.recv_timeout(second_reply.saturating_duration_since(Instant::now()))
                == Err(RecvTimeoutError::Timeout)
            {
                let mut name = Vec::new();
                push_string(&mut name, "WL-1");
                compositor.event(output, 4, &name).unwrap();
                compositor.done(&outputs).unwrap();
                let _ = hold_open.recv_timeout(Duration::from_secs(2));
            }
        });
        let result = super::PointerState::connect_on(connection, deadline);
        drop(finished);
        peer.join().unwrap();
        let error = result.err().expect("accepted a late output names reply");
        assert!(
            error.message.contains("read Wayland output names"),
            "{error:?}"
        );
        assert!(
            error.message.contains("reply deadline elapsed"),
            "{error:?}"
        );
    }

    #[test]
    fn the_output_check_while_a_button_is_held_gives_up_at_its_deadline() {
        use std::time::{Duration, Instant};
        use waldo_endpoints::scripted_compositor::ScriptedCompositor;

        let (connection, mut compositor) =
            ScriptedCompositor::pair(Duration::from_secs(5)).unwrap();
        let (finished, hold_open) = std::sync::mpsc::channel::<()>();
        let peer = std::thread::spawn(move || {
            answer_setup(&mut compositor, true, Instant::now());
            // The output check's round trip, which is never answered.
            compositor.read_until_sync().unwrap();
            let _ = hold_open.recv_timeout(Duration::from_secs(30));
        });
        let mut pointer =
            super::PointerState::connect_on(connection, Instant::now() + Duration::from_secs(2))
                .unwrap();
        pointer
            .held_buttons
            .insert(button_code(PointerButton::Primary));
        let mut controller = waldo_controller::Controller::new(Duration::from_secs(30));
        let owner = controller.connect();
        let authority = controller
            .begin_execution(controller.live_desktop(), owner, Duration::ZERO)
            .unwrap();
        // A move checks the outputs before it is sent, and that check
        // gives up at the Wayland deadline rather than wait on with the
        // button held.
        let failure = pointer
            .execute(
                &DesktopEndpoints::from_process_environment(),
                &waldo_protocol::Action::PointerMoveRelative {
                    delta: waldo_protocol::LogicalDelta { x: 1.0, y: 0.0 },
                },
                authority.cancellation(),
            )
            .unwrap_err();
        drop(finished);
        peer.join().unwrap();
        let error = failure.error();
        assert!(
            matches!(failure, super::ActionExecutionFailure::Indeterminate { .. }),
            "{failure:?}"
        );
        assert!(
            error.message.contains("read Wayland output changes"),
            "{error:?}"
        );
        assert!(
            error.message.contains("reply deadline elapsed"),
            "{error:?}"
        );
    }

    #[test]
    fn motion_and_scroll_beyond_the_fixed_point_range_are_refused() {
        use waldo_protocol::{Action, LogicalDelta};

        let relative = |x| Action::PointerMoveRelative {
            delta: LogicalDelta { x, y: 0.0 },
        };
        let scroll = |y| Action::Scroll {
            delta: LogicalDelta { x: 0.0, y },
        };

        let endpoints = DesktopEndpoints::from_process_environment();
        assert!(super::PreparedAction::from_action(&relative(8_388_607.0), &endpoints).is_ok());
        assert!(super::PreparedAction::from_action(&relative(1e100), &endpoints).is_err());
        assert!(super::PreparedAction::from_action(&scroll(-1e100), &endpoints).is_err());
        assert!(super::PreparedAction::from_action(&scroll(f64::NAN), &endpoints).is_err());
    }

    #[test]
    fn an_overlong_drag_is_refused_before_its_path_is_prepared() {
        let drag = waldo_protocol::Action::PointerDrag {
            from: LogicalPoint { x: 0.0, y: 0.0 },
            to: LogicalPoint { x: 10.0, y: 10.0 },
            button: PointerButton::Primary,
            duration_ms: u32::MAX,
        };

        let endpoints = DesktopEndpoints::from_process_environment();
        let Err(error) = super::PreparedAction::from_action(&drag, &endpoints) else {
            panic!("an overlong drag was prepared")
        };
        assert!(error.message.contains("duration"), "{}", error.message);
    }

    #[test]
    fn absolute_points_undo_the_output_transform_before_dispatch() {
        let cases = [
            (OutputTransform::Normal, (100, 60, 800, 600)),
            (OutputTransform::Rotate90, (60, 700, 600, 800)),
            (OutputTransform::Rotate180, (700, 540, 800, 600)),
            (OutputTransform::Rotate270, (540, 100, 600, 800)),
            (OutputTransform::Flipped, (700, 60, 800, 600)),
            (OutputTransform::Flipped90, (60, 100, 600, 800)),
            (OutputTransform::Flipped180, (100, 540, 800, 600)),
            (OutputTransform::Flipped270, (540, 700, 600, 800)),
        ];
        for (transform, expected) in cases {
            let mut output = output("transformed", -1200.0, 300.0, 800.0, 600.0);
            output.transform = transform;
            output.scale = 1.5;
            let geometry = DesktopGeometry {
                outputs: vec![output],
            };
            let point = PreparedPoint::new(
                LogicalPoint {
                    x: -1100.0,
                    y: 360.0,
                },
                &geometry,
            )
            .unwrap();
            assert_eq!(
                (point.x, point.y, point.width, point.height),
                expected,
                "{transform:?}"
            );
        }
    }

    #[test]
    fn desktop_coordinates_are_grounded_to_the_containing_output() {
        let geometry = DesktopGeometry {
            outputs: vec![
                output("left", -1920.0, -100.0, 1920.0, 1080.0),
                output("right", 0.0, 0.0, 2560.0, 1440.0),
            ],
        };

        let left = PreparedPoint::new(
            LogicalPoint {
                x: -960.0,
                y: 440.0,
            },
            &geometry,
        )
        .unwrap();
        assert_eq!(left.output, "left");
        assert_eq!(
            (left.x, left.y, left.width, left.height),
            (960, 540, 1920, 1080)
        );

        let right = PreparedPoint::new(
            LogicalPoint {
                x: 1280.0,
                y: 720.0,
            },
            &geometry,
        )
        .unwrap();
        assert_eq!(right.output, "right");
        assert_eq!(
            (right.x, right.y, right.width, right.height),
            (1280, 720, 2560, 1440)
        );

        assert!(PreparedPoint::new(LogicalPoint { x: 2560.0, y: 0.0 }, &geometry).is_err());
    }

    #[test]
    fn semantic_buttons_map_to_linux_input_codes() {
        assert_eq!(button_code(PointerButton::Primary), 0x110);
        assert_eq!(button_code(PointerButton::Secondary), 0x111);
        assert_eq!(button_code(PointerButton::Middle), 0x112);
        assert_eq!(button_code(PointerButton::Back), 0x113);
        assert_eq!(button_code(PointerButton::Forward), 0x114);
    }

    fn output(name: &str, x: f64, y: f64, width: f64, height: f64) -> OutputState {
        OutputState {
            id: OutputId(name.to_owned()),
            name: name.to_owned(),
            logical_bounds: LogicalRect {
                origin: LogicalPoint { x, y },
                width,
                height,
            },
            pixel_size: None,
            scale: 1.0,
            transform: OutputTransform::Normal,
            focused: false,
        }
    }
}
