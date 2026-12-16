use super::*;
use std::{
    collections::HashMap,
    ffi::CString,
    io::Write,
    os::fd::AsRawFd,
    os::unix::net::UnixStream,
    sync::{Arc, Mutex, mpsc},
    thread::JoinHandle,
};
use wayland_backend::{
    protocol::{Argument, Message},
    server::{Backend, ClientId, GlobalHandler, GlobalId, Handle, ObjectData, ObjectId},
};
use wayland_client::protocol::__interfaces::{
    WL_COMPOSITOR_INTERFACE, WL_OUTPUT_INTERFACE, WL_SEAT_INTERFACE, WL_SHM_INTERFACE,
};
use wayland_protocols::xdg::xdg_output::zv1::client::__interfaces::ZXDG_OUTPUT_MANAGER_V1_INTERFACE;
use wayland_protocols_wlr::layer_shell::v1::client::__interfaces::ZWLR_LAYER_SHELL_V1_INTERFACE;

const VALID_KEYMAP: &[u8] = b"xkb_keymap {\n xkb_keycodes { include \"evdev+aliases(qwerty)\" };\n xkb_types { include \"complete\" };\n xkb_compat { include \"complete\" };\n xkb_symbols { include \"pc+us+inet(evdev)\" };\n};\0";

#[derive(Clone, Debug)]
struct OutputSpec {
    name: String,
    logical: (i32, i32, i32, i32),
    native: (u32, u32),
    scale: f64,
}

impl OutputSpec {
    fn new(name: &str, x: i32, y: i32, width: i32, height: i32) -> Self {
        Self {
            name: name.into(),
            logical: (x, y, width, height),
            native: (width as u32, height as u32),
            scale: 1.0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeymapMode {
    Never,
    Valid,
    Invalid,
    NoKeymap,
}

#[derive(Clone, Copy, Debug)]
enum ConfigureMode {
    Immediate,
    Delay(Duration),
    Never,
}

#[derive(Clone)]
struct MockOptions {
    outputs: Vec<OutputSpec>,
    compositor_version: u32,
    seat_version: u32,
    initial_caps: Option<u32>,
    keymap: KeymapMode,
    configure: ConfigureMode,
    auto_frame_done: bool,
}

impl Default for MockOptions {
    fn default() -> Self {
        Self {
            outputs: vec![OutputSpec::new("out-0", 0, 0, 640, 400)],
            compositor_version: 4,
            seat_version: 5,
            initial_caps: None,
            keymap: KeymapMode::Never,
            configure: ConfigureMode::Immediate,
            auto_frame_done: true,
        }
    }
}

#[derive(Clone, Debug)]
struct CommitRecord {
    output: Option<String>,
    buffer: Option<u32>,
    input_empty: Option<bool>,
}

#[derive(Default, Debug)]
struct MockLog {
    violations: Vec<String>,
    commits: Vec<CommitRecord>,
    get_pointer: u32,
    get_keyboard: u32,
    release_pointer: u32,
    release_keyboard: u32,
    frame_requests: u32,
    frame_done: u32,
    configure_sent: u32,
    acked_configures: Vec<String>,
    keyboard_interactivity: Vec<(String, u32)>,
    layer_closed: Vec<String>,
    pointer_events: u32,
    buttons_sent: u32,
    keyboard_leaves_sent: u32,
    layers_created: Vec<String>,
}

struct MockGlobal {
    kind: GlobalKind,
}

#[derive(Clone)]
enum GlobalKind {
    Compositor,
    LayerShell,
    Shm,
    XdgManager,
    Seat,
    Output(OutputSpec),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ObjKind {
    Compositor,
    LayerShell,
    Shm,
    ShmPool,
    Buffer,
    Surface,
    Region,
    Output,
    XdgManager,
    XdgOutput,
    LayerSurface,
    Seat,
    Pointer,
    Keyboard,
    Callback,
}

struct MockObj {
    kind: ObjKind,
}

struct SurfaceRuntime {
    surface_id: ObjectId,
    pending_attach: Option<Option<u32>>,
    pending_input_region: Option<Option<u32>>,
    frames: Vec<ObjectId>,
}

struct LayerRuntime {
    output: String,
    object_id: ObjectId,
    surface_pid: u32,
    serial: u32,
    acked: bool,
    keyboard_interactivity: u32,
}

struct OutputRuntime {
    spec: OutputSpec,
    xdg_id: Option<ObjectId>,
}

struct MockData {
    shared: Arc<Mutex<MockLog>>,
    options: MockOptions,
    outputs: HashMap<String, OutputRuntime>,
    output_by_pid: HashMap<u32, String>,
    layers: Vec<LayerRuntime>,
    surfaces: HashMap<u32, SurfaceRuntime>,
    regions: HashMap<u32, Vec<(i32, i32, i32, i32)>>,
    seat: Option<ObjectId>,
    pointer: Option<ObjectId>,
    keyboard: Option<ObjectId>,
    next_serial: u32,
    scheduled: Vec<(Instant, ObjectId, u32)>,
    armed_click: Option<(String, f64, f64)>,
    auto_frame_done: bool,
}

impl MockData {
    fn new(shared: Arc<Mutex<MockLog>>, options: MockOptions) -> Self {
        let auto_frame_done = options.auto_frame_done;
        Self {
            shared,
            options,
            outputs: HashMap::new(),
            output_by_pid: HashMap::new(),
            layers: Vec::new(),
            surfaces: HashMap::new(),
            regions: HashMap::new(),
            seat: None,
            pointer: None,
            keyboard: None,
            next_serial: 1,
            scheduled: Vec::new(),
            armed_click: None,
            auto_frame_done,
        }
    }

    fn log(&self) -> std::sync::MutexGuard<'_, MockLog> {
        self.shared.lock().unwrap()
    }

    fn serial(&mut self) -> u32 {
        let serial = self.next_serial;
        self.next_serial += 1;
        serial
    }

    fn send_scheduled(&mut self, handle: &Handle) {
        let now = Instant::now();
        let due: Vec<_> = self
            .scheduled
            .iter()
            .enumerate()
            .filter(|(_, (at, _, _))| *at <= now)
            .map(|(index, _)| index)
            .collect();
        for index in due.into_iter().rev() {
            let (_, layer_id, serial) = self.scheduled.remove(index);
            send_layers_configure(handle, self, &layer_id, serial, 0, 0);
        }
    }
}

fn send(handle: &Handle, sender: &ObjectId, opcode: u16, args: Vec<Argument<ObjectId, i32>>) {
    let msg = Message {
        sender_id: sender.clone(),
        opcode,
        args: args.into_iter().collect(),
    };
    let _ = handle.send_event(msg);
}

fn send_layers_configure(
    handle: &Handle,
    data: &mut MockData,
    layer_id: &ObjectId,
    serial: u32,
    width: u32,
    height: u32,
) {
    data.log().configure_sent += 1;
    send(
        handle,
        layer_id,
        0,
        vec![
            Argument::Uint(serial),
            Argument::Uint(width),
            Argument::Uint(height),
        ],
    );
}

fn string_arg(value: &str) -> Argument<ObjectId, i32> {
    Argument::Str(Some(Box::new(CString::new(value).unwrap())))
}

fn send_output_events(handle: &Handle, object_id: &ObjectId, spec: &OutputSpec) {
    let (x, y, width, height) = spec.logical;
    send(
        handle,
        object_id,
        0,
        vec![
            Argument::Int(x),
            Argument::Int(y),
            Argument::Int(0),
            Argument::Int(0),
            Argument::Int(0),
            string_arg("DeskDive"),
            string_arg("Mock"),
            Argument::Int(0),
        ],
    );
    send(
        handle,
        object_id,
        1,
        vec![
            Argument::Uint(1),
            Argument::Int(spec.native.0 as i32),
            Argument::Int(spec.native.1 as i32),
            Argument::Int(60000),
        ],
    );
    send(handle, object_id, 2, vec![]);
    send(
        handle,
        object_id,
        3,
        vec![Argument::Int(spec.scale.round().max(1.0) as i32)],
    );
    send(handle, object_id, 4, vec![string_arg(&spec.name)]);
    send(handle, object_id, 5, vec![string_arg("Mock output")]);
    if (width, height) != (0, 0) {
        // xdg-output events are sent when the client binds xdg_output.
    }
}

fn send_xdg_events(handle: &Handle, xdg_id: &ObjectId, spec: &OutputSpec) {
    let (x, y, width, height) = spec.logical;
    send(handle, xdg_id, 0, vec![Argument::Int(x), Argument::Int(y)]);
    send(
        handle,
        xdg_id,
        1,
        vec![Argument::Int(width), Argument::Int(height)],
    );
    send(handle, xdg_id, 2, vec![]);
    send(handle, xdg_id, 3, vec![string_arg(&spec.name)]);
    send(handle, xdg_id, 4, vec![string_arg("Mock output")]);
}

fn send_keymap(handle: &Handle, keyboard: &ObjectId, mode: KeymapMode) {
    if mode == KeymapMode::Never {
        return;
    }
    let (format, bytes): (u32, &[u8]) = match mode {
        KeymapMode::Valid => (1, VALID_KEYMAP),
        KeymapMode::Invalid => (1, b"not a keymap\0"),
        KeymapMode::NoKeymap => (0, b""),
        KeymapMode::Never => unreachable!(),
    };
    let mut file = tempfile::tempfile().unwrap();
    file.write_all(bytes).unwrap();
    send(
        handle,
        keyboard,
        0,
        vec![
            Argument::Uint(format),
            Argument::Fd(file.as_raw_fd()),
            Argument::Uint(bytes.len() as u32),
        ],
    );
}

fn send_pointer_click(handle: &Handle, data: &mut MockData, output: &str, x: f64, y: f64) {
    let Some(pointer) = data.pointer.clone() else {
        data.log().violations.push("click without pointer".into());
        return;
    };
    let Some(layer) = data.layers.iter().find(|layer| layer.output == output) else {
        data.log().violations.push("click without layer".into());
        return;
    };
    let Some(surface) = data.surfaces.get(&layer.surface_pid) else {
        return;
    };
    let surface_id = surface.surface_id.clone();
    let serial = data.serial();
    send(
        handle,
        &pointer,
        0,
        vec![
            Argument::Uint(serial),
            Argument::Object(surface_id.clone()),
            Argument::Fixed((x * 256.0).round() as i32),
            Argument::Fixed((y * 256.0).round() as i32),
        ],
    );
    send(
        handle,
        &pointer,
        3,
        vec![
            Argument::Uint(serial),
            Argument::Uint(0),
            Argument::Uint(0x110),
            Argument::Uint(1),
        ],
    );
    let mut log = data.log();
    log.pointer_events += 1;
    log.buttons_sent += 1;
}

impl GlobalHandler<MockData> for MockGlobal {
    fn bind(
        self: Arc<Self>,
        handle: &Handle,
        data: &mut MockData,
        _: ClientId,
        _: GlobalId,
        object_id: ObjectId,
    ) -> Arc<dyn ObjectData<MockData>> {
        match &self.kind {
            GlobalKind::Compositor => Arc::new(MockObj {
                kind: ObjKind::Compositor,
            }),
            GlobalKind::LayerShell => Arc::new(MockObj {
                kind: ObjKind::LayerShell,
            }),
            GlobalKind::Shm => {
                send(handle, &object_id, 0, vec![Argument::Uint(0)]);
                Arc::new(MockObj { kind: ObjKind::Shm })
            }
            GlobalKind::XdgManager => Arc::new(MockObj {
                kind: ObjKind::XdgManager,
            }),
            GlobalKind::Seat => {
                data.seat = Some(object_id.clone());
                if let Some(caps) = data.options.initial_caps {
                    send(handle, &object_id, 0, vec![Argument::Uint(caps)]);
                }
                Arc::new(MockObj {
                    kind: ObjKind::Seat,
                })
            }
            GlobalKind::Output(spec) => {
                let pid = object_id.protocol_id();
                data.outputs.insert(
                    spec.name.clone(),
                    OutputRuntime {
                        spec: spec.clone(),
                        xdg_id: None,
                    },
                );
                data.output_by_pid.insert(pid, spec.name.clone());
                send_output_events(handle, &object_id, spec);
                Arc::new(MockObj {
                    kind: ObjKind::Output,
                })
            }
        }
    }
}

fn arg_uint(args: &[Argument<ObjectId, std::os::fd::OwnedFd>], index: usize) -> u32 {
    match &args[index] {
        Argument::Uint(value) => *value,
        other => panic!("expected uint at {index}, got {other:?}"),
    }
}

fn arg_int(args: &[Argument<ObjectId, std::os::fd::OwnedFd>], index: usize) -> i32 {
    match &args[index] {
        Argument::Int(value) => *value,
        other => panic!("expected int at {index}, got {other:?}"),
    }
}

fn arg_object(args: &[Argument<ObjectId, std::os::fd::OwnedFd>], index: usize) -> ObjectId {
    match &args[index] {
        Argument::Object(id) => id.clone(),
        other => panic!("expected object at {index}, got {other:?}"),
    }
}

fn arg_new_id(args: &[Argument<ObjectId, std::os::fd::OwnedFd>], index: usize) -> ObjectId {
    match &args[index] {
        Argument::NewId(id) => id.clone(),
        other => panic!("expected new id at {index}, got {other:?}"),
    }
}

impl ObjectData<MockData> for MockObj {
    fn request(
        self: Arc<Self>,
        handle: &Handle,
        data: &mut MockData,
        _: ClientId,
        msg: Message<ObjectId, std::os::fd::OwnedFd>,
    ) -> Option<Arc<dyn ObjectData<MockData>>> {
        let sender = &msg.sender_id;
        let sender_pid = sender.protocol_id();
        match (self.kind, msg.opcode) {
            (ObjKind::Compositor, 0) => {
                let id = arg_new_id(&msg.args, 0);
                data.surfaces.insert(
                    id.protocol_id(),
                    SurfaceRuntime {
                        surface_id: id,
                        pending_attach: None,
                        pending_input_region: None,
                        frames: Vec::new(),
                    },
                );
                Some(Arc::new(MockObj {
                    kind: ObjKind::Surface,
                }))
            }
            (ObjKind::Compositor, 1) => {
                let id = arg_new_id(&msg.args, 0);
                data.regions.insert(id.protocol_id(), Vec::new());
                Some(Arc::new(MockObj {
                    kind: ObjKind::Region,
                }))
            }
            (ObjKind::Compositor, 2) => None,
            (ObjKind::LayerShell, 0) => {
                let id = arg_new_id(&msg.args, 0);
                let surface = arg_object(&msg.args, 1);
                let output = arg_object(&msg.args, 2);
                let output_name = data
                    .output_by_pid
                    .get(&output.protocol_id())
                    .cloned()
                    .unwrap_or_else(|| format!("unknown-{}", output.protocol_id()));
                let serial = data.serial();
                data.layers.push(LayerRuntime {
                    output: output_name.clone(),
                    object_id: id.clone(),
                    surface_pid: surface.protocol_id(),
                    serial,
                    acked: false,
                    keyboard_interactivity: 0,
                });
                data.log().layers_created.push(output_name.clone());
                match data.options.configure {
                    ConfigureMode::Immediate => {
                        send_layers_configure(handle, data, &id, serial, 0, 0);
                    }
                    ConfigureMode::Delay(delay) => {
                        data.scheduled
                            .push((Instant::now() + delay, id.clone(), serial));
                    }
                    ConfigureMode::Never => {}
                }
                Some(Arc::new(MockObj {
                    kind: ObjKind::LayerSurface,
                }))
            }
            (ObjKind::LayerShell, 1) => None,
            (ObjKind::LayerSurface, 0..=3) => None,
            (ObjKind::LayerSurface, 4) => {
                let value = arg_uint(&msg.args, 0);
                let previous = data
                    .layers
                    .iter()
                    .find(|l| l.object_id == *sender)
                    .map(|layer| {
                        (
                            layer.output.clone(),
                            layer.keyboard_interactivity,
                            layer.surface_pid,
                        )
                    });
                if let Some((output, old_value, surface_pid)) = previous {
                    if old_value == 1
                        && value == 0
                        && let Some(keyboard) = data.keyboard.clone()
                        && let Some(surface) = data
                            .surfaces
                            .get(&surface_pid)
                            .map(|surface| surface.surface_id.clone())
                    {
                        let serial = data.serial();
                        send(
                            handle,
                            &keyboard,
                            2,
                            vec![Argument::Uint(serial), Argument::Object(surface)],
                        );
                        data.log().keyboard_leaves_sent += 1;
                    }
                    if let Some(layer) = data.layers.iter_mut().find(|l| l.object_id == *sender) {
                        layer.keyboard_interactivity = value;
                    }
                    data.log().keyboard_interactivity.push((output, value));
                }
                None
            }
            (ObjKind::LayerSurface, 6) => {
                let serial = arg_uint(&msg.args, 0);
                let output = data
                    .layers
                    .iter()
                    .find(|l| l.object_id == *sender)
                    .map(|l| (l.output.clone(), l.serial));
                if let Some((output, expected)) = output {
                    if expected == serial {
                        if let Some(layer) = data.layers.iter_mut().find(|l| l.object_id == *sender)
                        {
                            layer.acked = true;
                        }
                        data.log().acked_configures.push(output);
                    } else {
                        data.log()
                            .violations
                            .push(format!("bad ack serial for {output}"));
                    }
                }
                None
            }
            (ObjKind::LayerSurface, 5 | 7 | 8 | 9) => None,
            (ObjKind::Surface, 0) => {
                data.surfaces.remove(&sender_pid);
                None
            }
            (ObjKind::Surface, 1) => {
                let buffer = arg_object(&msg.args, 0);
                let buffer = (!buffer.is_null()).then(|| buffer.protocol_id());
                if let Some(surface) = data.surfaces.get_mut(&sender_pid) {
                    surface.pending_attach = Some(buffer);
                }
                if buffer.is_some()
                    && let Some(layer) = data
                        .layers
                        .iter()
                        .find(|layer| layer.surface_pid == sender_pid && !layer.acked)
                {
                    let output = layer.output.clone();
                    data.log()
                        .violations
                        .push(format!("attach before configure on {output}"));
                }
                None
            }
            (ObjKind::Surface, 3) => {
                let callback = arg_new_id(&msg.args, 0);
                if let Some(surface) = data.surfaces.get_mut(&sender_pid) {
                    surface.frames.push(callback);
                }
                data.log().frame_requests += 1;
                Some(Arc::new(MockObj {
                    kind: ObjKind::Callback,
                }))
            }
            (ObjKind::Surface, 5) => {
                let region = arg_object(&msg.args, 0);
                let region = (!region.is_null()).then(|| region.protocol_id());
                if let Some(surface) = data.surfaces.get_mut(&sender_pid) {
                    surface.pending_input_region = Some(region);
                }
                None
            }
            (ObjKind::Surface, 6) => {
                let output = data
                    .layers
                    .iter()
                    .find(|layer| layer.surface_pid == sender_pid)
                    .map(|layer| layer.output.clone());
                let (buffer, input_empty, frames) = match data.surfaces.get_mut(&sender_pid) {
                    Some(surface) => {
                        let buffer = surface.pending_attach.take().flatten();
                        let input_empty = match surface.pending_input_region.take() {
                            Some(Some(region)) => {
                                data.regions.get(&region).map(|rects| rects.is_empty())
                            }
                            Some(None) => Some(false),
                            None => None,
                        };
                        let frames = if data.auto_frame_done {
                            std::mem::take(&mut surface.frames)
                        } else {
                            Vec::new()
                        };
                        (buffer, input_empty, frames)
                    }
                    None => (None, None, Vec::new()),
                };
                let attached = buffer.is_some();
                data.log().commits.push(CommitRecord {
                    output: output.clone(),
                    buffer,
                    input_empty,
                });
                for callback in frames {
                    data.log().frame_done += 1;
                    send(handle, &callback, 0, vec![Argument::Uint(0)]);
                }
                if attached
                    && let Some((armed_output, x, y)) = data.armed_click.clone()
                    && output.as_deref() == Some(armed_output.as_str())
                {
                    data.armed_click = None;
                    send_pointer_click(handle, data, &armed_output, x, y);
                }
                None
            }
            (ObjKind::Surface, 2 | 4 | 7 | 8 | 9 | 10) => None,
            (ObjKind::Region, 0) => {
                data.regions.remove(&sender_pid);
                None
            }
            (ObjKind::Region, 1) => {
                let rect = (
                    arg_int(&msg.args, 0),
                    arg_int(&msg.args, 1),
                    arg_int(&msg.args, 2),
                    arg_int(&msg.args, 3),
                );
                data.regions.entry(sender_pid).or_default().push(rect);
                None
            }
            (ObjKind::Region, 2) => {
                if let Some(regions) = data.regions.get_mut(&sender_pid) {
                    regions.pop();
                }
                None
            }
            (ObjKind::XdgManager, 1) => {
                let xdg = arg_new_id(&msg.args, 0);
                let output = arg_object(&msg.args, 1);
                let output_name = data.output_by_pid.get(&output.protocol_id()).cloned();
                if let Some(name) = output_name
                    && let Some(runtime) = data.outputs.get_mut(&name)
                {
                    runtime.xdg_id = Some(xdg.clone());
                    let spec = runtime.spec.clone();
                    send_xdg_events(handle, &xdg, &spec);
                }
                Some(Arc::new(MockObj {
                    kind: ObjKind::XdgOutput,
                }))
            }
            (ObjKind::XdgManager, 0) => None,
            (ObjKind::XdgOutput, 0) => None,
            (ObjKind::Output, 0) => None,
            (ObjKind::Seat, 0) => {
                let id = arg_new_id(&msg.args, 0);
                data.pointer = Some(id.clone());
                data.log().get_pointer += 1;
                Some(Arc::new(MockObj {
                    kind: ObjKind::Pointer,
                }))
            }
            (ObjKind::Seat, 1) => {
                let id = arg_new_id(&msg.args, 0);
                data.keyboard = Some(id.clone());
                data.log().get_keyboard += 1;
                send_keymap(handle, &id, data.options.keymap);
                Some(Arc::new(MockObj {
                    kind: ObjKind::Keyboard,
                }))
            }
            (ObjKind::Seat, 2) => None,
            (ObjKind::Seat, 3) => None,
            (ObjKind::Pointer, 0) => None,
            (ObjKind::Pointer, 1) => {
                data.log().release_pointer += 1;
                None
            }
            (ObjKind::Keyboard, 0) => {
                data.log().release_keyboard += 1;
                None
            }
            (ObjKind::Shm, 0) => {
                let _id = arg_new_id(&msg.args, 0);
                Some(Arc::new(MockObj {
                    kind: ObjKind::ShmPool,
                }))
            }
            (ObjKind::Shm, 1) => None,
            (ObjKind::ShmPool, 0) => {
                let _id = arg_new_id(&msg.args, 0);
                Some(Arc::new(MockObj {
                    kind: ObjKind::Buffer,
                }))
            }
            (ObjKind::ShmPool, 1 | 2) => None,
            (ObjKind::Buffer, 0) => None,
            (ObjKind::Callback, _) => None,
            _ => None,
        }
    }

    fn destroyed(self: Arc<Self>, _: &Handle, _: &mut MockData, _: ClientId, _: ObjectId) {}
}

enum Command {
    ArmClick {
        output: String,
        x: f64,
        y: f64,
    },
    AddOutput(OutputSpec),
    RemoveOutput(String),
    SetOutputLayout {
        name: String,
        position: (i32, i32),
        size: (i32, i32),
    },
    SendLayerClosed {
        output: String,
    },
    SendCaps(u32),
    SendKeymap(KeymapMode),
    SendClick {
        output: String,
        x: f64,
        y: f64,
    },
    Shutdown,
}

struct CommandMessage {
    command: Command,
    reply: Option<mpsc::Sender<()>>,
}

struct MockCompositor {
    stream: Option<UnixStream>,
    shared: Arc<Mutex<MockLog>>,
    tx: mpsc::Sender<CommandMessage>,
    thread: Option<JoinHandle<()>>,
}

impl MockCompositor {
    fn new(options: MockOptions) -> Self {
        let (client_stream, server_stream) = UnixStream::pair().unwrap();
        let backend = Backend::<MockData>::new().unwrap();
        let mut handle = backend.handle();
        let shared = Arc::new(Mutex::new(MockLog::default()));
        let data = MockData::new(shared.clone(), options.clone());
        let mut output_globals = HashMap::new();
        handle.create_global::<MockData>(
            &WL_COMPOSITOR_INTERFACE,
            options.compositor_version,
            Arc::new(MockGlobal {
                kind: GlobalKind::Compositor,
            }),
        );
        handle.create_global::<MockData>(
            &ZWLR_LAYER_SHELL_V1_INTERFACE,
            4,
            Arc::new(MockGlobal {
                kind: GlobalKind::LayerShell,
            }),
        );
        handle.create_global::<MockData>(
            &WL_SHM_INTERFACE,
            1,
            Arc::new(MockGlobal {
                kind: GlobalKind::Shm,
            }),
        );
        handle.create_global::<MockData>(
            &ZXDG_OUTPUT_MANAGER_V1_INTERFACE,
            3,
            Arc::new(MockGlobal {
                kind: GlobalKind::XdgManager,
            }),
        );
        handle.create_global::<MockData>(
            &WL_SEAT_INTERFACE,
            options.seat_version,
            Arc::new(MockGlobal {
                kind: GlobalKind::Seat,
            }),
        );
        for spec in &options.outputs {
            let global = handle.create_global::<MockData>(
                &WL_OUTPUT_INTERFACE,
                4,
                Arc::new(MockGlobal {
                    kind: GlobalKind::Output(spec.clone()),
                }),
            );
            output_globals.insert(spec.name.clone(), global);
        }
        let _client_id = handle.insert_client(server_stream, Arc::new(())).unwrap();
        let (tx, rx) = mpsc::channel::<CommandMessage>();
        let thread = std::thread::Builder::new()
            .name("mock-wayland".into())
            .spawn(move || server_loop(backend, data, rx, output_globals))
            .unwrap();
        Self {
            stream: Some(client_stream),
            shared,
            tx,
            thread: Some(thread),
        }
    }

    fn log(&self) -> std::sync::MutexGuard<'_, MockLog> {
        self.shared.lock().unwrap()
    }

    fn connection(&mut self) -> Connection {
        Connection::from_socket(self.stream.take().unwrap()).unwrap()
    }

    fn windows(&mut self) -> Result<Windows, OverlayError> {
        let conn = self.connection();
        Windows::with_connection(conn)
    }

    fn command(&self, command: Command) {
        let (reply, done) = mpsc::channel();
        self.tx
            .send(CommandMessage {
                command,
                reply: Some(reply),
            })
            .unwrap();
        done.recv().unwrap();
    }
}

impl Drop for MockCompositor {
    fn drop(&mut self) {
        let (reply, done) = mpsc::channel();
        let _ = self.tx.send(CommandMessage {
            command: Command::Shutdown,
            reply: Some(reply),
        });
        let _ = done.recv_timeout(Duration::from_secs(2));
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn handle_command(
    handle: &Handle,
    data: &mut MockData,
    output_globals: &mut HashMap<String, GlobalId>,
    command: Command,
) -> bool {
    match command {
        Command::ArmClick { output, x, y } => {
            data.armed_click = Some((output, x, y));
        }
        Command::AddOutput(spec) => {
            let global = handle.create_global::<MockData>(
                &WL_OUTPUT_INTERFACE,
                4,
                Arc::new(MockGlobal {
                    kind: GlobalKind::Output(spec.clone()),
                }),
            );
            output_globals.insert(spec.name.clone(), global);
        }
        Command::RemoveOutput(name) => {
            if let Some(global) = output_globals.remove(&name) {
                handle.disable_global::<MockData>(global.clone());
                handle.remove_global::<MockData>(global);
            }
        }
        Command::SetOutputLayout {
            name,
            position,
            size,
        } => {
            if let Some(runtime) = data.outputs.get_mut(&name) {
                runtime.spec.logical = (position.0, position.1, size.0, size.1);
                let spec = runtime.spec.clone();
                if let Some(xdg) = runtime.xdg_id.clone() {
                    send(
                        handle,
                        &xdg,
                        0,
                        vec![Argument::Int(position.0), Argument::Int(position.1)],
                    );
                    send(
                        handle,
                        &xdg,
                        1,
                        vec![Argument::Int(size.0), Argument::Int(size.1)],
                    );
                    send(handle, &xdg, 2, vec![]);
                }
                let serial = data.serial();
                if let Some(layer) = data.layers.iter_mut().find(|layer| layer.output == name) {
                    layer.serial = serial;
                    layer.acked = false;
                    let layer_id = layer.object_id.clone();
                    send_layers_configure(handle, data, &layer_id, serial, 0, 0);
                }
                let _ = spec;
            }
        }
        Command::SendLayerClosed { output } => {
            if let Some(layer) = data.layers.iter().find(|layer| layer.output == output) {
                let layer_id = layer.object_id.clone();
                data.log().layer_closed.push(output);
                send(handle, &layer_id, 1, vec![]);
            }
        }
        Command::SendCaps(caps) => {
            if let Some(seat) = data.seat.clone() {
                send(handle, &seat, 0, vec![Argument::Uint(caps)]);
            }
        }
        Command::SendKeymap(mode) => {
            if let Some(keyboard) = data.keyboard.clone() {
                send_keymap(handle, &keyboard, mode);
            }
        }
        Command::SendClick { output, x, y } => {
            send_pointer_click(handle, data, &output, x, y);
        }
        Command::Shutdown => return true,
    }
    false
}

fn server_loop(
    mut backend: Backend<MockData>,
    mut data: MockData,
    rx: mpsc::Receiver<CommandMessage>,
    mut output_globals: HashMap<String, GlobalId>,
) {
    loop {
        if backend.dispatch_all_clients(&mut data).is_err() {
            return;
        }
        let handle = backend.handle();
        data.send_scheduled(&handle);
        let mut shutdown = false;
        let mut replies = Vec::new();
        loop {
            match rx.try_recv() {
                Ok(message) => {
                    if handle_command(&handle, &mut data, &mut output_globals, message.command) {
                        shutdown = true;
                    }
                    if let Some(reply) = message.reply {
                        replies.push(reply);
                    }
                    if shutdown {
                        break;
                    }
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => return,
            }
        }
        let _ = backend.flush(None);
        for reply in replies {
            let _ = reply.send(());
        }
        if shutdown {
            return;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn scene(pill: PillState, bounds: Rect) -> Scene {
    Scene {
        revision: 1,
        bounds,
        shapes: Vec::new(),
        pill,
    }
}

fn pixmap(width: u32, height: u32) -> Pixmap {
    let mut pixmap = Pixmap::new(width.max(1), height.max(1)).unwrap();
    pixmap.data_mut().fill(0);
    pixmap
}

fn pump_until<F>(windows: &mut Windows, timeout: Duration, mut ready: F) -> Vec<UiInput>
where
    F: FnMut(&Windows) -> bool,
{
    let deadline = Instant::now() + timeout;
    let mut inputs = Vec::new();
    loop {
        inputs.extend(windows.poll().unwrap());
        if ready(windows) {
            return inputs;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for compositor state"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn present_visible(windows: &mut Windows, workspace: Rect, pill_bounds: Rect, revision: u64) {
    let was_visible = windows.visible;
    let mut canvas = Pixmap::new(workspace.width, workspace.height).unwrap();
    canvas.data_mut().fill(0);
    let pill = pixmap(pill_bounds.width, pill_bounds.height);
    windows
        .draw(Some(&canvas), &pill, workspace, pill_bounds, revision)
        .unwrap();
    if !was_visible {
        windows.set_visible(true).unwrap();
    }
}

#[test]
fn initial_configure_is_waited_for_before_attaching() {
    let spec = OutputSpec::new("out-0", 0, 0, 800, 300);
    let mut compositor = MockCompositor::new(MockOptions {
        outputs: vec![spec],
        configure: ConfigureMode::Delay(Duration::from_millis(60)),
        ..Default::default()
    });
    let mut windows = compositor.windows().unwrap();
    assert_eq!(windows.state.layers.len(), 1);
    assert!(windows.state.layers[0].configured);
    assert!(compositor.log().configure_sent >= 1);

    let workspace = windows.workspace().unwrap();
    let layout = PillLayout::new(&scene(PillState::Running, workspace), workspace);
    present_visible(&mut windows, workspace, layout.bounds, 1);
    let log = compositor.log();
    assert!(
        log.violations.is_empty(),
        "violations: {:?}",
        log.violations
    );
    assert!(log.acked_configures.iter().any(|name| name == "out-0"));
}

#[test]
fn missing_initial_configure_fails_overlay_setup() {
    let spec = OutputSpec::new("out-0", 0, 0, 320, 200);
    let mut compositor = MockCompositor::new(MockOptions {
        outputs: vec![spec],
        configure: ConfigureMode::Never,
        ..Default::default()
    });
    let err = compositor.windows().err().expect("setup must fail");
    assert!(
        matches!(err, OverlayError::Unavailable(_)),
        "expected unavailable, got {err:?}"
    );
    assert!(err.to_string().contains("configure"), "{err}");
}

#[test]
fn old_compositor_version_is_rejected() {
    let spec = OutputSpec::new("out-0", 0, 0, 320, 200);
    let mut compositor = MockCompositor::new(MockOptions {
        outputs: vec![spec],
        compositor_version: 3,
        ..Default::default()
    });
    let err = compositor.windows().err().expect("setup must fail");
    assert!(err.to_string().contains("wl_compositor"), "{err}");
}

#[test]
fn scene_transition_click_is_decoded_against_the_frame_on_screen() {
    let spec = OutputSpec::new("out-0", 0, 0, 800, 300);
    let mut compositor = MockCompositor::new(MockOptions {
        outputs: vec![spec],
        initial_caps: Some(3),
        ..Default::default()
    });
    let mut windows = compositor.windows().unwrap();
    pump_until(&mut windows, Duration::from_secs(1), |_| {
        compositor.log().get_pointer >= 1
    });
    let workspace = windows.workspace().unwrap();
    let running = PillLayout::new(&scene(PillState::Running, workspace), workspace);
    let paused = PillLayout::new(&scene(PillState::Paused, workspace), workspace);
    let stop = running.stop.unwrap();
    let stop_global_x = running.bounds.x + stop.x + stop.width as i32 / 2;
    let stop_global_y = running.bounds.y + stop.y + stop.height as i32 / 2;
    // In the new Paused layout this same screen point lies on Resume.
    let paused_hit = paused.hit_test(
        &PillState::Paused,
        stop_global_x - paused.bounds.x,
        stop_global_y - paused.bounds.y,
        tokio::time::Instant::now(),
    );
    assert_eq!(paused_hit, Some(OverlayEvent::ResumeClicked));

    present_visible(&mut windows, workspace, running.bounds, 1);
    compositor.command(Command::ArmClick {
        output: "out-0".into(),
        x: stop_global_x as f64,
        y: stop_global_y as f64,
    });
    let mut canvas = Pixmap::new(workspace.width, workspace.height).unwrap();
    canvas.data_mut().fill(0);
    let pill = pixmap(paused.bounds.width, paused.bounds.height);
    windows
        .draw(Some(&canvas), &pill, workspace, paused.bounds, 2)
        .unwrap();
    let inputs = windows.poll().unwrap();
    let click = inputs
        .into_iter()
        .find_map(|input| match input {
            UiInput::Click { x, y, revision } => Some((x, y, revision)),
            _ => None,
        })
        .expect("click during draw");
    let expected_x = stop_global_x - running.bounds.x;
    let expected_y = stop_global_y - running.bounds.y;
    assert_eq!(
        click,
        (expected_x, expected_y, Some(1)),
        "click must be decoded with the old displayed bounds and revision"
    );
    let local = (click.0, click.1);
    assert_eq!(
        running.hit_test(
            &PillState::Running,
            local.0,
            local.1,
            tokio::time::Instant::now()
        ),
        Some(OverlayEvent::StopClicked)
    );
}

#[test]
fn pill_is_docked_to_one_real_output_on_multi_monitor_layouts() {
    let specs = vec![
        OutputSpec::new("left", 0, 0, 1920, 1080),
        OutputSpec::new("right", 1920, 0, 1600, 900),
    ];
    let mut compositor = MockCompositor::new(MockOptions {
        outputs: specs,
        ..Default::default()
    });
    let windows = compositor.windows().unwrap();
    let workspace = windows.workspace().unwrap();
    assert_eq!(
        workspace,
        Rect {
            x: 0,
            y: 0,
            width: 3520,
            height: 1080
        }
    );
    let host = windows.pill_workspace(workspace).unwrap();
    assert_eq!(
        host,
        Rect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080
        }
    );
    let layout = PillLayout::new(&scene(PillState::Running, workspace), host);
    assert!(layout.bounds.x >= host.x);
    assert!(layout.bounds.x + layout.bounds.width as i32 <= host.x + host.width as i32);
    let stop = layout.stop.unwrap();
    assert!(stop.x >= 0 && stop.x + stop.width as i32 <= layout.bounds.width as i32);
    let union_layout = PillLayout::new(&scene(PillState::Running, workspace), workspace);
    let union_stop = union_layout.stop.unwrap();
    let union_stop_x = union_layout.bounds.x + union_stop.x;
    assert!(
        union_stop_x >= host.width as i32,
        "the test layout should exercise the old off-output Stop position"
    );
}

#[test]
fn partial_hide_failure_does_not_commit_half_the_outputs() {
    let specs = vec![
        OutputSpec::new("out-0", 0, 0, 200, 120),
        OutputSpec::new("out-1", 200, 0, 200, 120),
    ];
    let mut compositor = MockCompositor::new(MockOptions {
        outputs: specs,
        ..Default::default()
    });
    let mut windows = compositor.windows().unwrap();
    let workspace = windows.workspace().unwrap();
    let layout = PillLayout::new(
        &scene(PillState::Running, workspace),
        windows.pill_workspace(workspace).unwrap(),
    );
    present_visible(&mut windows, workspace, layout.bounds, 1);
    assert!(windows.visible);
    let commits_before = compositor.log().commits.len();
    windows.fail_buffer_after = Some(1);
    let err = windows.set_visible(false).unwrap_err();
    assert!(err.to_string().contains("injected"), "{err}");
    assert!(windows.visible, "hide failure must keep HUD visible");
    let log = compositor.log();
    assert_eq!(
        log.commits.len(),
        commits_before,
        "no transparent frame may be committed when another output fails to allocate"
    );
    drop(log);
    windows.fail_buffer_after = None;
    windows.set_visible(false).unwrap();
    assert!(!windows.visible);
    let hidden_commits: Vec<_> = compositor
        .log()
        .commits
        .iter()
        .skip(commits_before)
        .filter(|commit| commit.input_empty == Some(true))
        .cloned()
        .collect();
    assert_eq!(hidden_commits.len(), 2);
    windows.set_visible(true).unwrap();
    assert!(windows.visible);
    let restored = compositor.log().commits.last().cloned().unwrap();
    assert!(restored.buffer.is_some());
}

#[test]
fn hide_frame_timeout_fails_and_restores_visibility() {
    let spec = OutputSpec::new("out-0", 0, 0, 320, 200);
    let mut compositor = MockCompositor::new(MockOptions {
        outputs: vec![spec],
        auto_frame_done: false,
        ..Default::default()
    });
    let mut windows = compositor.windows().unwrap();
    let workspace = windows.workspace().unwrap();
    let layout = PillLayout::new(&scene(PillState::Running, workspace), workspace);
    present_visible(&mut windows, workspace, layout.bounds, 1);
    assert!(windows.visible);
    let commits_before = compositor.log().commits.len();
    let err = windows.set_visible(false).unwrap_err();
    assert!(err.to_string().contains("timed out"), "{err}");
    assert!(windows.visible, "timed out hide must restore the HUD");
    let log = compositor.log();
    assert!(
        log.commits.len() > commits_before,
        "cached frame should be reattached"
    );
    let last = log.commits.last().unwrap();
    assert!(last.buffer.is_some());
    assert!(last.input_empty == Some(false));
}

#[test]
fn hotplug_adds_a_layer_and_requests_full_redraw() {
    let spec = OutputSpec::new("out-0", 0, 0, 320, 200);
    let mut compositor = MockCompositor::new(MockOptions {
        outputs: vec![spec],
        ..Default::default()
    });
    let mut windows = compositor.windows().unwrap();
    let workspace = windows.workspace().unwrap();
    let layout = PillLayout::new(&scene(PillState::Running, workspace), workspace);
    present_visible(&mut windows, workspace, layout.bounds, 1);
    let _ = windows.take_full_redraw();
    compositor.command(Command::AddOutput(OutputSpec::new(
        "out-1", 320, 0, 320, 200,
    )));
    pump_until(&mut windows, Duration::from_secs(2), |windows| {
        windows.state.layers.len() == 2 && windows.state.layers.iter().all(|layer| layer.configured)
    });
    let workspace = windows.workspace().unwrap();
    assert_eq!(workspace.width, 640);
    assert!(
        windows.take_full_redraw(),
        "new output must force full redraw"
    );
    let layout = PillLayout::new(
        &scene(PillState::Running, workspace),
        windows.pill_workspace(workspace).unwrap(),
    );
    present_visible(&mut windows, workspace, layout.bounds, 2);
    let log = compositor.log();
    assert!(log.violations.is_empty(), "{:?}", log.violations);
    assert!(
        log.commits
            .iter()
            .rev()
            .any(|commit| commit.output.as_deref() == Some("out-1") && commit.buffer.is_some())
    );
}

#[test]
fn removing_the_host_output_moves_the_pill_to_the_remaining_output() {
    let specs = vec![
        OutputSpec::new("out-0", 0, 0, 320, 200),
        OutputSpec::new("out-1", 0, 200, 320, 200),
    ];
    let mut compositor = MockCompositor::new(MockOptions {
        outputs: specs,
        ..Default::default()
    });
    let mut windows = compositor.windows().unwrap();
    let workspace = windows.workspace().unwrap();
    let layout = PillLayout::new(
        &scene(PillState::Running, workspace),
        windows.pill_workspace(workspace).unwrap(),
    );
    present_visible(&mut windows, workspace, layout.bounds, 1);
    let old_host = windows.state.host.clone().unwrap();
    assert_eq!(
        windows
            .state
            .layers
            .iter()
            .find(|l| l.surface.id() == old_host)
            .unwrap()
            .output,
        windows
            .state
            .outputs
            .iter()
            .find(|o| o.name == "out-0")
            .unwrap()
            .global_name
    );
    compositor.command(Command::RemoveOutput("out-0".into()));
    pump_until(&mut windows, Duration::from_secs(2), |windows| {
        windows.state.layers.len() == 1
            && windows.state.layers.iter().all(|layer| layer.configured)
            && windows.state.outputs.len() == 1
    });
    let workspace = windows.workspace().unwrap();
    assert_eq!(
        workspace,
        Rect {
            x: 0,
            y: 200,
            width: 320,
            height: 200
        }
    );
    let host_space = windows.pill_workspace(workspace).unwrap();
    assert_eq!(host_space, workspace);
    let layout = PillLayout::new(&scene(PillState::Running, workspace), host_space);
    present_visible(&mut windows, workspace, layout.bounds, 2);
    assert_eq!(
        windows.state.displayed.as_ref().unwrap().host,
        windows.state.host.clone().unwrap()
    );
    assert_ne!(windows.state.host.as_ref().unwrap(), &old_host);
}

#[test]
fn rearranging_outputs_moves_host_and_editing_focus() {
    let specs = vec![
        OutputSpec::new("out-0", 0, 0, 320, 200),
        OutputSpec::new("out-1", 320, 0, 320, 200),
    ];
    let mut compositor = MockCompositor::new(MockOptions {
        outputs: specs,
        initial_caps: Some(3),
        keymap: KeymapMode::Valid,
        ..Default::default()
    });
    let mut windows = compositor.windows().unwrap();
    pump_until(&mut windows, Duration::from_secs(1), |windows| {
        compositor.log().get_keyboard >= 1 && windows.state.keymap_received
    });
    if !windows.state.xkb_usable() {
        eprintln!("skipping editing focus check: libxkbcommon/keymap unavailable");
        return;
    }
    let workspace = windows.workspace().unwrap();
    let layout = PillLayout::new(
        &scene(PillState::Editing, workspace),
        windows.pill_workspace(workspace).unwrap(),
    );
    present_visible(&mut windows, workspace, layout.bounds, 1);
    windows.set_editing(true).unwrap();
    assert!(windows.state.editing);
    let out0_surface = windows
        .state
        .layers
        .iter()
        .find(|layer| {
            windows
                .state
                .outputs
                .iter()
                .any(|o| o.name == "out-0" && o.global_name == layer.output)
        })
        .unwrap()
        .surface
        .id();
    assert_eq!(windows.state.editing_host.as_ref(), Some(&out0_surface));
    compositor.command(Command::SetOutputLayout {
        name: "out-0".into(),
        position: (320, 0),
        size: (320, 200),
    });
    compositor.command(Command::SetOutputLayout {
        name: "out-1".into(),
        position: (0, 0),
        size: (320, 200),
    });
    pump_until(&mut windows, Duration::from_secs(2), |windows| {
        windows
            .state
            .outputs
            .iter()
            .all(|output| match output.name.as_str() {
                "out-0" => output.position == Some((320, 0)),
                "out-1" => output.position == Some((0, 0)),
                _ => false,
            })
            && windows.state.layers.iter().all(|layer| layer.configured)
    });
    let workspace = windows.workspace().unwrap();
    let host_space = windows.pill_workspace(workspace).unwrap();
    assert_eq!(
        host_space,
        Rect {
            x: 0,
            y: 0,
            width: 320,
            height: 200
        }
    );
    let layout = PillLayout::new(&scene(PillState::Editing, workspace), host_space);
    present_visible(&mut windows, workspace, layout.bounds, 2);
    let out1_surface = windows
        .state
        .layers
        .iter()
        .find(|layer| {
            windows
                .state
                .outputs
                .iter()
                .any(|o| o.name == "out-1" && o.global_name == layer.output)
        })
        .unwrap()
        .surface
        .id();
    assert_eq!(windows.state.host.as_ref(), Some(&out1_surface));
    assert_eq!(windows.state.editing_host.as_ref(), Some(&out1_surface));
    assert!(windows.state.editing);
    assert!(
        !windows
            .state
            .inputs
            .iter()
            .any(|input| matches!(input, UiInput::FocusLost)),
        "keyboard leave on the old host must not cancel editing during handoff"
    );
    assert!(
        compositor.log().keyboard_leaves_sent > 0,
        "the mock compositor should have sent the old host's keyboard leave"
    );
    pump_until(&mut windows, Duration::from_secs(1), |_| {
        let log = compositor.log();
        let out0_last = log
            .keyboard_interactivity
            .iter()
            .rev()
            .find(|(name, _)| name == "out-0")
            .map(|(_, value)| *value);
        let out1_last = log
            .keyboard_interactivity
            .iter()
            .rev()
            .find(|(name, _)| name == "out-1")
            .map(|(_, value)| *value);
        out0_last == Some(0) && out1_last == Some(1)
    });
    let log = compositor.log();
    let out0_last = log
        .keyboard_interactivity
        .iter()
        .rev()
        .find(|(name, _)| name == "out-0")
        .map(|(_, value)| *value);
    let out1_last = log
        .keyboard_interactivity
        .iter()
        .rev()
        .find(|(name, _)| name == "out-1")
        .map(|(_, value)| *value);
    assert_eq!(out0_last, Some(0));
    assert_eq!(out1_last, Some(1));
}

#[test]
fn resize_without_workspace_change_does_not_zero_fill_canvas() {
    let specs = vec![
        OutputSpec::new("out-0", 0, 0, 700, 300),
        OutputSpec::new("out-1", 300, 0, 300, 300),
    ];
    let mut compositor = MockCompositor::new(MockOptions {
        outputs: specs,
        ..Default::default()
    });
    let mut windows = compositor.windows().unwrap();
    let workspace = windows.workspace().unwrap();
    assert_eq!(workspace.width, 700);
    let layout = PillLayout::new(
        &scene(PillState::Running, workspace),
        windows.pill_workspace(workspace).unwrap(),
    );
    present_visible(&mut windows, workspace, layout.bounds, 1);
    let _ = windows.take_full_redraw();
    let non_host_pid = windows
        .state
        .layers
        .iter()
        .find(|layer| {
            windows
                .state
                .outputs
                .iter()
                .any(|o| o.name == "out-1" && o.global_name == layer.output)
        })
        .unwrap()
        .surface
        .id();
    let commits_before = compositor.log().commits.len();
    compositor.command(Command::SetOutputLayout {
        name: "out-1".into(),
        position: (300, 0),
        size: (250, 250),
    });
    pump_until(&mut windows, Duration::from_secs(2), |windows| {
        windows
            .state
            .outputs
            .iter()
            .any(|output| output.name == "out-1" && output.logical_size == Some((250, 250)))
            && windows
                .state
                .layers
                .iter()
                .any(|layer| layer.surface.id() == non_host_pid && layer.size == (250, 250))
    });
    let workspace_after = windows.workspace().unwrap();
    assert_eq!(
        workspace_after, workspace,
        "resize must keep the union unchanged"
    );
    assert!(windows.take_full_redraw());
    let before = windows
        .state
        .layers
        .iter()
        .find(|layer| layer.surface.id() == non_host_pid)
        .unwrap()
        .canvas
        .len();
    assert_eq!(before, 0, "geometry change clears stale cached canvas");
    let pill = pixmap(layout.bounds.width, layout.bounds.height);
    windows
        .draw(None, &pill, workspace_after, layout.bounds, 2)
        .unwrap();
    let layer = windows
        .state
        .layers
        .iter()
        .find(|layer| layer.surface.id() == non_host_pid)
        .unwrap();
    assert_eq!(
        layer.canvas.len(),
        0,
        "partial draw must not zero-fill canvas"
    );
    assert!(
        windows
            .state
            .inputs
            .iter()
            .any(|input| matches!(input, UiInput::Redraw))
    );
    let _ = commits_before;
}

#[test]
fn closed_layer_drops_focus_and_workspace_moves_to_remaining_output() {
    let specs = vec![
        OutputSpec::new("out-0", 0, 0, 320, 200),
        OutputSpec::new("out-1", 0, 200, 320, 200),
    ];
    let mut compositor = MockCompositor::new(MockOptions {
        outputs: specs,
        initial_caps: Some(3),
        keymap: KeymapMode::Valid,
        ..Default::default()
    });
    let mut windows = compositor.windows().unwrap();
    pump_until(&mut windows, Duration::from_secs(1), |windows| {
        compositor.log().get_keyboard >= 1 && windows.state.keymap_received
    });
    let editing_supported = windows.state.xkb_usable();
    let workspace = windows.workspace().unwrap();
    let layout = PillLayout::new(
        &scene(PillState::Editing, workspace),
        windows.pill_workspace(workspace).unwrap(),
    );
    present_visible(&mut windows, workspace, layout.bounds, 1);
    if editing_supported {
        windows.set_editing(true).unwrap();
        assert!(windows.state.editing);
    }
    compositor.command(Command::SendLayerClosed {
        output: "out-0".into(),
    });
    let inputs = pump_until(&mut windows, Duration::from_secs(2), |windows| {
        windows.state.layers.len() == 1 && windows.state.layers.iter().all(|layer| layer.configured)
    });
    assert!(!windows.state.editing);
    assert!(windows.state.editing_host.is_none());
    if editing_supported {
        assert!(
            inputs
                .iter()
                .any(|input| matches!(input, UiInput::FocusLost))
        );
    }
    let workspace = windows.workspace().unwrap();
    assert_eq!(
        workspace,
        Rect {
            x: 0,
            y: 200,
            width: 320,
            height: 200
        }
    );
    let layout = PillLayout::new(&scene(PillState::Running, workspace), workspace);
    present_visible(&mut windows, workspace, layout.bounds, 2);
    assert!(windows.state.host.is_some());
    assert!(!compositor.log().layer_closed.is_empty());
}

#[test]
fn editing_requires_usable_xkb_and_releases_on_invalid_keymap() {
    let spec = OutputSpec::new("out-0", 0, 0, 320, 200);
    let mut compositor = MockCompositor::new(MockOptions {
        outputs: vec![spec.clone()],
        initial_caps: Some(3),
        keymap: KeymapMode::Never,
        ..Default::default()
    });
    let mut windows = compositor.windows().unwrap();
    pump_until(&mut windows, Duration::from_secs(1), |_| {
        compositor.log().get_keyboard >= 1
    });
    assert!(!windows.state.xkb_usable());
    let workspace = windows.workspace().unwrap();
    let layout = PillLayout::new(&scene(PillState::Editing, workspace), workspace);
    present_visible(&mut windows, workspace, layout.bounds, 1);
    windows.set_editing(true).unwrap();
    assert!(!windows.state.editing);
    assert!(windows.state.editing_host.is_none());
    assert!(
        compositor
            .log()
            .keyboard_interactivity
            .iter()
            .all(|(_, value)| *value == 0),
        "must not request exclusive keyboard without a usable XKB state"
    );
    let inputs = windows.poll().unwrap();
    assert!(
        inputs
            .iter()
            .any(|input| matches!(input, UiInput::FocusLost))
    );
    drop(windows);

    let mut compositor = MockCompositor::new(MockOptions {
        outputs: vec![spec],
        initial_caps: Some(3),
        keymap: KeymapMode::Valid,
        ..Default::default()
    });
    let mut windows = compositor.windows().unwrap();
    pump_until(&mut windows, Duration::from_secs(1), |windows| {
        compositor.log().get_keyboard >= 1 && windows.state.keymap_received
    });
    if !windows.state.xkb_usable() {
        eprintln!("skipping invalid keymap check: libxkbcommon/keymap unavailable");
        return;
    }
    let workspace = windows.workspace().unwrap();
    let layout = PillLayout::new(&scene(PillState::Editing, workspace), workspace);
    present_visible(&mut windows, workspace, layout.bounds, 1);
    windows.set_editing(true).unwrap();
    assert!(windows.state.editing);
    compositor.command(Command::SendKeymap(KeymapMode::NoKeymap));
    let inputs = pump_until(&mut windows, Duration::from_secs(1), |windows| {
        !windows.state.xkb_usable()
            && !windows.state.editing
            && compositor
                .log()
                .keyboard_interactivity
                .iter()
                .rev()
                .find(|(name, _)| name == "out-0")
                .map(|(_, value)| *value)
                == Some(0)
    });
    assert!(
        inputs
            .iter()
            .any(|input| matches!(input, UiInput::FocusLost))
    );
    assert!(windows.state.editing_host.is_none());
    drop(windows);

    let mut compositor = MockCompositor::new(MockOptions {
        outputs: vec![OutputSpec::new("out-0", 0, 0, 320, 200)],
        initial_caps: Some(3),
        keymap: KeymapMode::Invalid,
        ..Default::default()
    });
    let mut windows = compositor.windows().unwrap();
    pump_until(&mut windows, Duration::from_secs(1), |windows| {
        compositor.log().get_keyboard >= 1 && windows.state.keymap_received
    });
    assert!(!windows.state.xkb_usable());
    let workspace = windows.workspace().unwrap();
    let layout = PillLayout::new(&scene(PillState::Editing, workspace), workspace);
    present_visible(&mut windows, workspace, layout.bounds, 1);
    windows.set_editing(true).unwrap();
    assert!(!windows.state.editing);
    assert!(
        compositor
            .log()
            .keyboard_interactivity
            .iter()
            .all(|(_, value)| *value == 0)
    );
}

#[test]
fn seat_capability_loss_releases_and_reacquires_devices() {
    let spec = OutputSpec::new("out-0", 0, 0, 320, 200);
    let mut compositor = MockCompositor::new(MockOptions {
        outputs: vec![spec],
        initial_caps: Some(3),
        ..Default::default()
    });
    let mut windows = compositor.windows().unwrap();
    pump_until(&mut windows, Duration::from_secs(1), |_| {
        let log = compositor.log();
        log.get_pointer >= 1 && log.get_keyboard >= 1
    });
    assert!(windows.state.pointer.is_some());
    assert!(windows.state.keyboard.is_some());
    compositor.command(Command::SendCaps(0));
    pump_until(&mut windows, Duration::from_secs(1), |_| {
        let log = compositor.log();
        log.release_pointer >= 1 && log.release_keyboard >= 1
    });
    assert!(windows.state.pointer.is_none());
    assert!(windows.state.keyboard.is_none());
    compositor.command(Command::SendCaps(3));
    pump_until(&mut windows, Duration::from_secs(1), |_| {
        let log = compositor.log();
        log.get_pointer >= 2 && log.get_keyboard >= 2
    });
    assert!(windows.state.pointer.is_some());
    assert!(windows.state.keyboard.is_some());
}

#[test]
fn redundant_editing_release_does_not_commit() {
    let spec = OutputSpec::new("out-0", 0, 0, 320, 200);
    let mut compositor = MockCompositor::new(MockOptions {
        outputs: vec![spec],
        ..Default::default()
    });
    let mut windows = compositor.windows().unwrap();
    let workspace = windows.workspace().unwrap();
    let layout = PillLayout::new(&scene(PillState::Running, workspace), workspace);
    present_visible(&mut windows, workspace, layout.bounds, 1);
    let commits = compositor.log().commits.len();
    let interactions = compositor.log().keyboard_interactivity.len();
    windows.set_editing(false).unwrap();
    assert_eq!(compositor.log().commits.len(), commits);
    assert_eq!(compositor.log().keyboard_interactivity.len(), interactions);
}

#[test]
fn scene_maps_proportionally_to_the_logical_workspace() {
    let workspace = Rect {
        x: 0,
        y: 0,
        width: 1600,
        height: 600,
    };
    // A uniform 2x grim capture on a 1x+2x desktop has the same dimensions as
    // a native union would, but must still use proportional logical mapping.
    let scene_bounds = Rect {
        x: 0,
        y: 0,
        width: 3200,
        height: 1200,
    };
    let center = NormPoint::from_pixel(scene_bounds, 400, 400).unwrap();
    let scene = Scene {
        revision: 2,
        bounds: scene_bounds,
        shapes: vec![
            OverlayShape::Circle {
                center,
                radius_px: 20.0,
            },
            OverlayShape::Box {
                bounds: Rect {
                    x: 400,
                    y: 400,
                    width: 800,
                    height: 400,
                },
            },
        ],
        pill: PillState::Running,
    };
    let mapped = map_scene_to_logical(&scene, workspace).unwrap();
    assert_eq!(mapped.bounds, workspace);
    assert_eq!(
        mapped.shapes[0],
        OverlayShape::Circle {
            center,
            radius_px: 20.0,
        }
    );
    match mapped.shapes[1] {
        OverlayShape::Box { bounds } => {
            assert_eq!(bounds.x, 200);
            assert_eq!(bounds.y, 200);
            assert_eq!(bounds.width, 400);
            assert!(bounds.height.abs_diff(200) <= 1, "{bounds:?}");
        }
        ref other => panic!("unexpected shape {other:?}"),
    }

    let negative = Rect {
        x: -200,
        y: 0,
        width: 300,
        height: 100,
    };
    let small = Rect {
        x: 0,
        y: 0,
        width: 300,
        height: 100,
    };
    let scene = Scene {
        revision: 3,
        bounds: small,
        shapes: vec![OverlayShape::Box {
            bounds: Rect {
                x: 0,
                y: 0,
                width: 150,
                height: 50,
            },
        }],
        pill: PillState::Running,
    };
    let mapped = map_scene_to_logical(&scene, negative).unwrap();
    assert_eq!(
        mapped.shapes,
        vec![OverlayShape::Box {
            bounds: Rect {
                x: -200,
                y: 0,
                width: 150,
                height: 50,
            },
        }]
    );
}

#[test]
fn workspace_bounds_union_and_intersection_cover_negative_offsets() {
    let a = Rect {
        x: -100,
        y: 0,
        width: 100,
        height: 50,
    };
    let b = Rect {
        x: 0,
        y: -20,
        width: 80,
        height: 70,
    };
    let all = union(a, b);
    assert_eq!(
        all,
        Rect {
            x: -100,
            y: -20,
            width: 180,
            height: 70
        }
    );
    assert_eq!(intersection_area(a, b), 0);
    assert_eq!(intersection_area(a, all), 5000);
}

#[test]
fn canvas_crop_maps_workspace_origin_to_each_output() {
    let mut canvas = Pixmap::new(8, 6).unwrap();
    canvas.data_mut().fill(0);
    let stride = canvas.width() as usize * 4;
    let offset = stride + 2 * 4;
    canvas.data_mut()[offset..offset + 4].copy_from_slice(&[10, 20, 30, 40]);
    let workspace = Rect {
        x: 0,
        y: 0,
        width: 8,
        height: 6,
    };
    let out = Rect {
        x: -2,
        y: -1,
        width: 5,
        height: 3,
    };
    let crop = crop_canvas_rgba(&canvas, workspace, out, 5, 3);
    let di = (2 * 5 + 4) * 4;
    assert_eq!(&crop[di..di + 4], &[10, 20, 30, 40]);
    assert_eq!(&crop[0..4], &[0, 0, 0, 0]);
}

#[test]
fn compose_swizzles_to_argb8888_and_blends_pill_over_canvas() {
    let canvas = [10, 20, 30, 255, 40, 50, 60, 128];
    let mut pill = Pixmap::new(1, 1).unwrap();
    pill.data_mut().copy_from_slice(&[100, 50, 25, 128]);
    let out = compose_bgra(&canvas, 2, 1, Some((&pill, 1, 0)));
    assert_eq!(&out[0..4], &[30, 20, 10, 255]);
    let blend =
        |src: u8, dst: u8| (u16::from(src) + (u16::from(dst) * 127 + 127) / 255).min(255) as u8;
    assert_eq!(out[4], blend(25, 60));
    assert_eq!(out[5], blend(50, 50));
    assert_eq!(out[6], blend(100, 40));
    assert_eq!(out[7], blend(128, 128));
}

#[test]
fn pointer_coordinates_use_floor_for_right_edge_pixels() {
    assert_eq!(pill_click_position((100.0, 40.0), (66, 18)), (34, 22));
    assert_eq!(pill_click_position((50.4, 18.2), (66, 18)), (-16, 0));
    assert_eq!(pill_click_position((9.6, 9.9), (0, 0)), (9, 9));
}

#[test]
fn input_region_is_only_the_pill_on_its_host_output() {
    let output = Rect {
        x: 100,
        y: 50,
        width: 200,
        height: 100,
    };
    let pill = Rect {
        x: 150,
        y: 40,
        width: 80,
        height: 30,
    };
    assert_eq!(
        pill_input_rect(output, (200, 100), pill, true),
        Some((50, 0, 80, 20))
    );
    assert_eq!(pill_input_rect(output, (200, 100), pill, false), None);
}

#[test]
fn failed_rollback_after_hide_timeout_marks_overlay_hidden() {
    let spec = OutputSpec::new("out-0", 0, 0, 320, 200);
    let mut compositor = MockCompositor::new(MockOptions {
        outputs: vec![spec],
        auto_frame_done: false,
        ..Default::default()
    });
    let mut windows = compositor.windows().unwrap();
    let workspace = windows.workspace().unwrap();
    let layout = PillLayout::new(&scene(PillState::Running, workspace), workspace);
    present_visible(&mut windows, workspace, layout.bounds, 1);
    let _ = windows.take_full_redraw();
    // The hide allocation consumes the single allowed buffer; rollback then
    // fails to allocate its cached frame.
    windows.fail_buffer_after = Some(1);
    let err = windows.set_visible(false).unwrap_err();
    assert!(err.to_string().contains("restoring"), "{err}");
    assert!(!windows.visible);
    assert!(windows.state.displayed.is_none());
    assert!(windows.take_full_redraw());
    windows.fail_buffer_after = None;
    windows.set_visible(true).unwrap();
    assert!(windows.visible);
    assert!(windows.state.displayed.is_some());
}

#[test]
fn output_translation_redraws_and_keeps_pointer_mapping_local() {
    let spec = OutputSpec::new("out-0", 84, 0, 800, 300);
    let mut compositor = MockCompositor::new(MockOptions {
        outputs: vec![spec],
        initial_caps: Some(3),
        ..Default::default()
    });
    let mut windows = compositor.windows().unwrap();
    pump_until(&mut windows, Duration::from_secs(1), |_| {
        compositor.log().get_pointer >= 1
    });
    let workspace = windows.workspace().unwrap();
    assert_eq!(workspace.x, 84);
    let host_space = windows.pill_workspace(workspace).unwrap();
    let layout = PillLayout::new(&scene(PillState::Paused, workspace), host_space);
    present_visible(&mut windows, workspace, layout.bounds, 1);
    assert!(windows.take_full_redraw());
    let stop = layout.stop.unwrap();
    let stop_local = (
        stop.x + stop.width as i32 / 2,
        stop.y + stop.height as i32 / 2,
    );
    let pill_local = windows.state.displayed.as_ref().unwrap().pill_local;

    compositor.command(Command::SetOutputLayout {
        name: "out-0".into(),
        position: (0, 0),
        size: (800, 300),
    });
    pump_until(&mut windows, Duration::from_secs(2), |windows| {
        windows
            .state
            .outputs
            .iter()
            .any(|output| output.position == Some((0, 0)))
            && windows.state.layers.iter().all(|layer| layer.configured)
    });
    assert!(
        windows.take_full_redraw(),
        "translation must trigger a geometry redraw"
    );

    // Click the old surface coordinates before any redraw updates Displayed.
    compositor.command(Command::SendClick {
        output: "out-0".into(),
        x: f64::from(pill_local.0 + stop_local.0),
        y: f64::from(pill_local.1 + stop_local.1),
    });
    let inputs = windows.poll().unwrap();
    let click = inputs
        .into_iter()
        .find_map(|input| match input {
            UiInput::Click { x, y, revision } => Some((x, y, revision)),
            _ => None,
        })
        .expect("click from translated output");
    assert_eq!(click, (stop_local.0, stop_local.1, Some(1)));
    assert_eq!(
        layout.hit_test(
            &PillState::Paused,
            click.0,
            click.1,
            tokio::time::Instant::now()
        ),
        Some(OverlayEvent::StopClicked)
    );
}

#[test]
fn removing_an_equal_output_forces_a_redraw() {
    let specs = vec![
        OutputSpec::new("out-0", 0, 0, 800, 300),
        OutputSpec::new("out-1", 800, 0, 800, 300),
    ];
    let mut compositor = MockCompositor::new(MockOptions {
        outputs: specs,
        ..Default::default()
    });
    let mut windows = compositor.windows().unwrap();
    let workspace = windows.workspace().unwrap();
    let layout = PillLayout::new(
        &scene(PillState::Running, workspace),
        windows.pill_workspace(workspace).unwrap(),
    );
    present_visible(&mut windows, workspace, layout.bounds, 1);
    let _ = windows.take_full_redraw();
    compositor.command(Command::RemoveOutput("out-1".into()));
    let inputs = pump_until(&mut windows, Duration::from_secs(2), |windows| {
        windows.state.outputs.len() == 1
            && windows.state.layers.len() == 1
            && windows.state.layers.iter().all(|layer| layer.configured)
    });
    assert_eq!(windows.workspace().unwrap().width, 800);
    assert!(windows.take_full_redraw());
    assert!(inputs.iter().any(|input| matches!(input, UiInput::Redraw)));
}

#[test]
fn removing_the_last_output_defers_until_a_new_layer_returns() {
    let spec = OutputSpec::new("out-0", 0, 0, 320, 200);
    let mut compositor = MockCompositor::new(MockOptions {
        outputs: vec![spec],
        ..Default::default()
    });
    let mut windows = compositor.windows().unwrap();
    let workspace = windows.workspace().unwrap();
    let layout = PillLayout::new(&scene(PillState::Running, workspace), workspace);
    present_visible(&mut windows, workspace, layout.bounds, 1);
    let _ = windows.take_full_redraw();
    compositor.command(Command::RemoveOutput("out-0".into()));
    pump_until(&mut windows, Duration::from_secs(2), |windows| {
        windows.state.outputs.is_empty() && windows.state.layers.is_empty()
    });
    assert!(!windows.ready());
    assert!(windows.workspace().is_err());
    compositor.command(Command::AddOutput(OutputSpec::new("out-1", 0, 0, 320, 200)));
    let inputs = pump_until(&mut windows, Duration::from_secs(2), |windows| {
        windows.ready()
            && windows.state.layers.len() == 1
            && windows.state.layers.iter().all(|layer| layer.configured)
    });
    assert!(windows.take_full_redraw());
    assert!(inputs.iter().any(|input| matches!(input, UiInput::Redraw)));
}

#[test]
fn stalled_registry_is_bounded_during_startup() {
    let (client, _server) = std::os::unix::net::UnixStream::pair().unwrap();
    let connection = Connection::from_socket(client).unwrap();
    let started = Instant::now();
    let error = Windows::with_connection(connection).err().unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
    assert!(matches!(error, OverlayError::Unavailable(_)), "{error:?}");
    assert!(error.to_string().contains("timed out"), "{error}");
}

#[test]
fn pill_anchor_prefers_a_wide_output_over_a_narrow_panel() {
    let specs = vec![
        OutputSpec::new("panel", 0, 0, 320, 200),
        OutputSpec::new("main", 320, 0, 800, 200),
    ];
    let mut compositor = MockCompositor::new(MockOptions {
        outputs: specs,
        ..Default::default()
    });
    let windows = compositor.windows().unwrap();
    let workspace = windows.workspace().unwrap();
    assert_eq!(
        windows.pill_workspace(workspace).unwrap(),
        Rect {
            x: 320,
            y: 0,
            width: 800,
            height: 200
        }
    );
}
