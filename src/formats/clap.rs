// This is only partially implemented
// TODO: save extensions and check if get_extension returns null pointers
// TODO: sort out index/id mismatch

use std::ffi::{c_char, c_void, CStr, CString};
use std::mem::zeroed;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use clap_sys::audio_buffer::*;
use clap_sys::entry::*;
use clap_sys::events::*;
use clap_sys::id::clap_id;
use clap_sys::ext::{audio_ports::*};
// use clap_sys::ext::audio_ports_activation::*;
use clap_sys::ext::audio_ports_config::*;
use clap_sys::ext::gui::*;
use clap_sys::ext::latency::*;
use clap_sys::ext::log::*;
use clap_sys::ext::params::*;
use clap_sys::ext::state::*;
use clap_sys::ext::tail::*;
use clap_sys::ext::thread_check::*;
use clap_sys::ext::thread_pool::*;
use clap_sys::ext::track_info::*;
use clap_sys::factory::plugin_factory::*;
use clap_sys::host::*;
use clap_sys::plugin::*;
use clap_sys::process::*;
use clap_sys::stream::{clap_istream, clap_ostream};
use clap_sys::version::{clap_version_is_compatible, CLAP_VERSION};

use ringbuf::traits::Producer;
use ringbuf::HeapProd;

use crate::audio_bus::{AudioBusDescriptor, IOConfigutaion};
use crate::discovery::PluginDescriptor;
use crate::error::{err, Error};
use crate::event::{HostIssuedEvent, PluginIssuedEvent};
use crate::formats::Common;
use crate::heapless_vec::{HeaplessString, HeaplessVec};
use crate::host::Host;
use crate::plugin::PluginInner;
use crate::thread_check::{
    ensure_main_thread, ensure_non_main_thread, is_main_thread, is_thread_checking_enabled,
};
use crate::track::Track;
use crate::utils::macos_exec_location;
use crate::{BlockSize, SampleRate, WindowIDType};

struct Clap {
    lib: libloading::Library,
    entry: *const clap_plugin_entry,
    factory: *const clap_plugin_factory,
    plugin: *const clap_plugin,
    host: Option<Box<clap_host>>,
    host_data: Option<Box<HostData>>,
    process: clap_process,
    block_size: BlockSize,
    sample_rate: SampleRate,
    in_events: EventBuffer,
    out_events: EventBuffer,
    active: AtomicBool,
    processing: AtomicBool,
    /// Set by the main thread when the plugin must be re-activated. The audio thread stops
    /// processing, then the main thread deactivates/activates and clears it.
    reconfigure_pending: AtomicBool,
    last_io_config: Option<IOConfigutaion>,
    track_details: Option<Track>,
    /// (param id, param index) sorted by id, for mapping plugin-issued ids on the audio thread.
    param_id_to_index: Vec<(clap_id, i32)>,
}

type EventBuffer = HeaplessVec<ClapEvent, 64>;

#[derive(Clone, Copy)]
union ClapEvent {
    header: clap_event_header,
    note: clap_event_note,
    _note_expression: clap_event_note_expression,
    param_value: clap_event_param_value,
    _param_mod: clap_event_param_mod,
    _param_gesture: clap_event_param_gesture,
    // Note: This one is kinda long. Maybe add a special case for it
    // transport: clap_event_transport,
    midi: clap_event_midi,
    _midi_sysex: clap_event_midi_sysex,
    _midi2: clap_event_midi2,
}

// Everything in this must be thread-safe or not mutated.
struct HostData {
    plugin_issued_events_producer: HeapProd<PluginIssuedEvent>,
    host: Host,
    plugin: *const clap_plugin,
    // Pointed to by `clap_host`, so they must live as long as it.
    _name: CString,
    _vendor: CString,
    _url: CString,
    _version: CString,
}

unsafe fn get_extension<T>(plugin: *const clap_plugin, extension: &CStr) -> Option<&T> {
    let plugin = &*plugin;
    let ext = (plugin.get_extension?)(plugin, extension.as_ptr());
    if ext.is_null() {
        return None;
    }
    Some(&*(ext as *const T))
}

pub fn load(
    path: &Path,
    id: &str,
    common: Common,
) -> Result<(Box<dyn PluginInner>, PluginDescriptor), Error> {
    unsafe {
        let mut plugin = Clap::load_factory(path).map_err(|e| Error {
            message: format!("Failed to load CLAP plugin factory: {}", e),
        })?;
        let descriptors = plugin.get_descriptors(path).map_err(|e| Error {
            message: format!("Failed to get CLAP plugin descriptors: {}", e),
        })?;

        for descriptor in descriptors.iter() {
            if descriptor.id == id {
                plugin.load_plugin(id, common).map_err(|e| Error {
                    message: format!("Failed to load CLAP plugin: {}", e),
                })?;

                return Ok((Box::new(plugin), descriptor.clone()));
            }
        }

        Err(Error {
            message: format!("No CLAP plugin found with ID: {}", id),
        })
    }
}

pub(crate) fn get_descriptor(path: &Path) -> Vec<PluginDescriptor> {
    unsafe {
        Clap::load_factory(path)
            .and_then(|p| p.get_descriptors(path))
            .unwrap_or(vec![])
    }
}

impl Clap {
    unsafe fn load_factory(path: &Path) -> Result<Self, Box<dyn std::error::Error>> {
        let Some(path) = macos_exec_location(path) else {
            return Err(Box::new(crate::error::Error {
                message: "Not a valid Mac plugin".to_string(),
            }));
        };

        let lib = libloading::Library::new(&path)?;
        let entry_symbol: libloading::Symbol<*const clap_plugin_entry> = lib.get(b"clap_entry")?;
        let entry = *entry_symbol;

        if entry.is_null() {
            return Err(Box::new(Error {
                message: "CLAP entry is null".to_string(),
            }));
        }

        let path_cstr = CString::new(path.to_str().unwrap()).unwrap();

        if !(*entry).init.unwrap()(path_cstr.as_ptr()) {
            return Err(Box::new(Error {
                message: "CLAP entry init failed".to_string(),
            }));
        }

        let factory = (*entry).get_factory.unwrap()(CLAP_PLUGIN_FACTORY_ID.as_ptr())
            as *const clap_plugin_factory;

        if factory.is_null() {
            (*entry).deinit.unwrap()();
            return Err(Box::new(Error {
                message: "CLAP plugin has no plugin factory".to_string(),
            }));
        }

        Ok(Clap {
            lib,
            factory,
            entry,
            host: None,
            host_data: None,
            plugin: std::ptr::null_mut(),
            process: zeroed(),
            block_size: 512,
            sample_rate: 44100,
            in_events: HeaplessVec::new(),
            out_events: HeaplessVec::new(),
            active: AtomicBool::new(false),
            processing: AtomicBool::new(false),
            reconfigure_pending: AtomicBool::new(false),
            last_io_config: None,
            track_details: None,
            param_id_to_index: Vec::new(),
        })
    }

    unsafe fn load_plugin(
        &mut self,
        id: &str,
        common: Common,
    ) -> Result<(), Box<dyn std::error::Error>> {
        assert!(!self.entry.is_null(), "CLAP entry is not initialized");
        assert!(!self.factory.is_null(), "CLAP factory is not initialized");

        if !clap_version_is_compatible((*self.entry).clap_version) {
            return Err(Box::new(Error {
                message: "Incompatible CLAP version".to_string(),
            }));
        }

        let mut host_data = Box::new(HostData {
            _name: CString::new(common.host.name).unwrap(),
            _vendor: CString::new(common.host.vendor).unwrap(),
            _version: CString::new(common.host.version).unwrap(),
            _url: CString::new(common.host.url).unwrap(),
            plugin_issued_events_producer: common.plugin_issued_events_producer,
            // Assigned below
            plugin: std::ptr::null(),
            host: common.host,
        });

        let clap_host_ = Box::new(clap_host {
            clap_version: CLAP_VERSION,
            host_data: &mut *host_data as *mut _ as *mut c_void,
            name: host_data._name.as_ptr(),
            vendor: host_data._vendor.as_ptr(),
            url: host_data._url.as_ptr(),
            version: host_data._version.as_ptr(),
            get_extension: Some(clap_callback_get_extension),
            request_restart: Some(clap_callback_request_restart),
            request_process: Some(clap_callback_request_process),
            request_callback: Some(clap_callback_request_callback),
        });

        let id_c_str = CString::new(id).unwrap();

        let plugin =
            (*self.factory).create_plugin.unwrap()(self.factory, &*clap_host_, id_c_str.as_ptr());

        if plugin.is_null() {
            return Err(Box::new(Error {
                message: format!("Failed to create CLAP plugin with ID: {}", id),
            }));
        }

        host_data.plugin = plugin;

        if !(*plugin).init.unwrap()(plugin) {
            (*plugin).destroy.unwrap()(plugin);
            return Err(Box::new(Error {
                message: format!("Failed to initialize CLAP plugin with ID: {}", id),
            }));
        }

        self.host = Some(clap_host_);
        self.host_data = Some(host_data);
        self.plugin = plugin;

        // From here on `Drop` destroys the plugin on failure.
        if !self.activate() {
            return Err(Box::new(Error {
                message: format!("Failed to activate CLAP plugin with ID: {}", id),
            }));
        }

        self.last_io_config = Some(self.get_current_io_configuration());
        self.rebuild_param_map();

        // let io_config = self.get_io_configuration();

        // let port_activation = (*self.plugin).get_extension.unwrap()(
        //     self.plugin,
        //     CLAP_EXT_AUDIO_PORTS_ACTIVATION.as_ptr(),
        // ) as *const clap_plugin_audio_ports_activation;

        // for bus in io_config.audio_inputs.iter() {
        //     let is_input = true;
        //     (*port_activation).set_active(self.plugin, is_input)
        // }

        Ok(())
    }

    unsafe fn get_descriptors(
        &self,
        path: &Path,
    ) -> Result<Vec<PluginDescriptor>, Box<dyn std::error::Error>> {
        let count = (*self.factory).get_plugin_count.unwrap()(self.factory);

        let mut descriptors = Vec::with_capacity(count as usize);

        for i in 0..count {
            let desc = (*self.factory).get_plugin_descriptor.unwrap()(self.factory, i);
            descriptors.push(PluginDescriptor {
                name: std::ffi::CStr::from_ptr((*desc).name)
                    .to_string_lossy()
                    .into_owned(),
                id: std::ffi::CStr::from_ptr((*desc).id)
                    .to_string_lossy()
                    .into_owned(),
                version: std::ffi::CStr::from_ptr((*desc).version)
                    .to_string_lossy()
                    .into_owned(),
                vendor: std::ffi::CStr::from_ptr((*desc).vendor)
                    .to_string_lossy()
                    .into_owned(),
                path: path.to_path_buf(),
                format: crate::discovery::Format::Clap,
                initial_latency: 0,
            });
        }

        Ok(descriptors)
    }

    unsafe fn activate(&mut self) -> bool {
        ensure_main_thread("[CLAP] Clap::activate");
        if self.active.load(Ordering::Acquire) {
            return true;
        }

        let plugin = &*self.plugin;

        if !plugin.activate.unwrap()(
            self.plugin,
            self.sample_rate as f64,
            1,
            self.block_size.max(1) as u32,
        ) {
            eprintln!("Failed to activate CLAP plugin");
            return false;
        }

        self.active.store(true, Ordering::Release);
        true
    }

    unsafe fn deactivate(&mut self) {
        ensure_main_thread("[CLAP] Clap::deactivate");
        if !self.active.load(Ordering::Acquire) {
            return;
        }

        let plugin = &*self.plugin;

        plugin.deactivate.unwrap()(self.plugin);

        self.active.store(false, Ordering::Release);
    }

    /// {Audio thread}
    unsafe fn start_processing(&mut self) -> bool {
        ensure_non_main_thread("[CLAP] Clap::start_processing");
        debug_assert!(self.active.load(Ordering::Acquire));

        let plugin = &*self.plugin;

        if !plugin.start_processing.unwrap()(self.plugin) {
            return false;
        }

        self.processing.store(true, Ordering::Release);
        true
    }

    /// {Audio thread}
    unsafe fn stop_processing(&mut self) {
        ensure_non_main_thread("[CLAP] Clap::stop_processing");
        if !self.processing.load(Ordering::Acquire) {
            return;
        }

        let plugin = &*self.plugin;

        plugin.stop_processing.unwrap()(self.plugin);

        self.processing.store(false, Ordering::Release);
    }

    /// {Main thread} Re-activates with the current sample rate/block size. If the audio thread is
    /// processing, this is deferred until it has stopped (see `process` and `editor_updates`).
    unsafe fn request_reconfigure(&mut self) {
        self.reconfigure_pending.store(true, Ordering::Release);
        self.try_finish_reconfigure();
    }

    /// {Main thread}
    unsafe fn try_finish_reconfigure(&mut self) {
        if !self.reconfigure_pending.load(Ordering::Acquire)
            || self.processing.load(Ordering::Acquire)
        {
            return;
        }

        self.deactivate();
        self.activate();
        self.reconfigure_pending.store(false, Ordering::Release);
    }

    fn rebuild_param_map(&mut self) {
        self.param_id_to_index.clear();
        unsafe {
            let Some(params) = get_extension::<clap_plugin_params>(self.plugin, CLAP_EXT_PARAMS)
            else {
                return;
            };

            let count = params.count.unwrap()(self.plugin);
            for index in 0..count {
                let mut info: clap_param_info = zeroed();
                if params.get_info.unwrap()(self.plugin, index, &mut info) {
                    self.param_id_to_index.push((info.id, index as i32));
                }
            }
        }
        self.param_id_to_index.sort_unstable_by_key(|(id, _)| *id);
    }

    fn param_index_for_id(&self, id: clap_id) -> Option<i32> {
        self.param_id_to_index
            .binary_search_by_key(&id, |(id, _)| *id)
            .ok()
            .map(|i| self.param_id_to_index[i].1)
    }

    fn get_current_io_configuration(&self) -> IOConfigutaion {
        ensure_main_thread("[CLAP] Clap::get_io_configuration");

        unsafe {
            let mut audio_inputs = HeaplessVec::new();
            let mut audio_outputs = HeaplessVec::new();

            if let Some(ports) =
                get_extension::<clap_plugin_audio_ports>(self.plugin, CLAP_EXT_AUDIO_PORTS)
            {
                let input_count = ports.count.unwrap()(self.plugin, true);
                let output_count = ports.count.unwrap()(self.plugin, false);

                assert!(input_count <= 16);
                assert!(output_count <= 16);

                for i in 0..input_count {
                    let is_input = true;

                    let mut info: clap_audio_port_info = zeroed();

                    ports.get.unwrap()(self.plugin, i, is_input, &mut info);

                    audio_inputs
                        .push(AudioBusDescriptor {
                            channels: info.channel_count as usize,
                        })
                        .unwrap();
                }

                for i in 0..output_count {
                    let is_input = false;

                    let mut info: clap_audio_port_info = zeroed();

                    ports.get.unwrap()(self.plugin, i, is_input, &mut info);

                    audio_outputs
                        .push(AudioBusDescriptor {
                            channels: info.channel_count as usize,
                        })
                        .unwrap();
                }
            }

            crate::audio_bus::IOConfigutaion {
                audio_inputs,
                audio_outputs,
                event_inputs_count: 0,
            }
        }
    }
}

fn access_host_data<'a>(host: &'a mut clap_host) -> &'a mut HostData {
    unsafe {
        let host_data_ptr = (*host).host_data as *mut HostData;
        &mut *host_data_ptr
    }
}

#[no_mangle]
pub unsafe extern "C" fn clap_callback_request_restart(host: *const clap_host) {}

#[no_mangle]
pub unsafe extern "C" fn clap_callback_get_extension(
    _host: *const clap_host,
    ext: *const c_char,
) -> *const c_void {
    if CStr::from_ptr(ext) == CLAP_EXT_GUI {
        static GUI: clap_host_gui = clap_host_gui {
            resize_hints_changed: Some(clap_callback_do_nothing),
            request_resize: Some(clap_callback_resize_window),
            request_show: Some(clap_callback_send_request_editor_open),
            request_hide: Some(clap_callback_send_request_editor_close),
            closed: Some(clap_callback_do_gui_closed),
        };

        return &GUI as *const _ as *const c_void;
    } else if CStr::from_ptr(ext) == CLAP_EXT_LATENCY {
        static LATENCY: clap_host_latency = clap_host_latency {
            changed: Some(clap_callback_send_io_changed),
        };

        return &LATENCY as *const _ as *const c_void;
    } else if CStr::from_ptr(ext) == CLAP_EXT_LOG {
        static LOG: clap_host_log = clap_host_log {
            log: Some(clap_callback_log),
        };

        return &LOG as *const _ as *const c_void;
    } else if CStr::from_ptr(ext) == CLAP_EXT_AUDIO_PORTS {
        // static PORTS: clap_host_audio_ports = clap_host_audio_ports { is_rescan_flag_supported: todo!(), rescan: todo!() };

        // return &PORTS as *const _ as *const c_void;
    } else if CStr::from_ptr(ext) == CLAP_EXT_AUDIO_PORTS_CONFIG {
        static PORTS_CONFIG: clap_host_audio_ports_config = clap_host_audio_ports_config {
            rescan: Some(clap_callback_send_io_changed),
        };

        return &PORTS_CONFIG as *const _ as *const c_void;
    } else if CStr::from_ptr(ext) == CLAP_EXT_THREAD_POOL {
        static POOL: clap_host_thread_pool = clap_host_thread_pool {
            request_exec: Some(clap_callback_thread_pool_request_exec),
        };

        return &POOL as *const _ as *const c_void;
    } else if CStr::from_ptr(ext) == CLAP_EXT_THREAD_CHECK {
        if is_thread_checking_enabled() {
            static THREAD_CHECK: clap_host_thread_check = clap_host_thread_check {
                is_main_thread: Some(clap_callback_is_main_thread),
                is_audio_thread: Some(clap_callback_is_audio_thread),
            };

            return &THREAD_CHECK as *const _ as *const c_void;
        }
    } else if CStr::from_ptr(ext) == CLAP_EXT_TAIL {
        static TAIL: clap_host_tail = clap_host_tail {
            changed: Some(clap_callback_tail_changed),
        };

        return &TAIL as *const _ as *const c_void;
    }

    println!(
        "[CLAP] Unimplemented extension: {}",
        std::ffi::CStr::from_ptr(ext).to_string_lossy()
    );

    std::ptr::null()
}

#[no_mangle]
pub unsafe extern "C" fn clap_callback_request_process(host: *const clap_host) {}

#[no_mangle]
pub unsafe extern "C" fn clap_callback_request_callback(host: *const clap_host) {}

#[no_mangle]
pub unsafe extern "C" fn clap_callback_resize_window(
    host: *const clap_host,
    w: u32,
    h: u32,
) -> bool {
    access_host_data(&mut *(host as *mut _))
        .plugin_issued_events_producer
        .try_push(PluginIssuedEvent::ResizeWindow(w as usize, h as usize))
        .is_ok()
}

#[no_mangle]
pub unsafe extern "C" fn clap_callback_send_io_changed(host: *const clap_host) {
    let _ = access_host_data(&mut *(host as *mut _))
        .plugin_issued_events_producer
        .try_push(PluginIssuedEvent::IOChanged);
}

#[no_mangle]
pub unsafe extern "C" fn clap_callback_is_main_thread(_host: *const clap_host) -> bool {
    is_main_thread()
}

#[no_mangle]
pub unsafe extern "C" fn clap_callback_is_audio_thread(_host: *const clap_host) -> bool {
    !is_main_thread()
}

#[no_mangle]
pub unsafe extern "C" fn clap_callback_send_request_editor_open(host: *const clap_host) -> bool {
    let _ = access_host_data(&mut *(host as *mut _))
        .plugin_issued_events_producer
        .try_push(PluginIssuedEvent::RequestEditorOpen);

    // Note: The host may not actually handle this. There may need to be some kind of "can do" for
    //       hosts.
    true
}

#[no_mangle]
pub unsafe extern "C" fn clap_callback_send_request_editor_close(host: *const clap_host) -> bool {
    let _ = access_host_data(&mut *(host as *mut _))
        .plugin_issued_events_producer
        .try_push(PluginIssuedEvent::RequestEditorClose);

    // Note: The host may not actually handle this. There may need to be some kind of "can do" for
    //       hosts.
    true
}

#[no_mangle]
pub unsafe extern "C" fn clap_callback_tail_changed(host: *const clap_host) {
    let host_data = access_host_data(&mut *(host as *mut _));

    // TODO: get this value's initial state and send an event for it.

    if let Some(tail_ext) = get_extension::<clap_plugin_tail>(host_data.plugin, CLAP_EXT_TAIL) {
        let tail = tail_ext.get.unwrap()(host_data.plugin);

        let _ = host_data
            .plugin_issued_events_producer
            .try_push(PluginIssuedEvent::TailLengthChanged(tail as usize));
    }
}

#[no_mangle]
pub unsafe extern "C" fn clap_callback_do_nothing(_host: *const clap_host) {}

#[no_mangle]
pub unsafe extern "C" fn clap_callback_do_gui_closed(host: *const clap_host, closed: bool) {
    // TODO
}

#[no_mangle]
pub unsafe extern "C" fn clap_istream_read(
    istream: *const clap_istream,
    buffer: *mut c_void,
    size: u64,
) -> i64 {
    if size == 0 || buffer.is_null() {
        return 0;
    }
    let our_data = &mut *((*istream).ctx as *mut Vec<u8>);
    let their_data = std::slice::from_raw_parts_mut(buffer as *mut u8, size as usize);

    let mut read = 0;

    while read < their_data.len() {
        // Data is reversed
        if let Some(byte) = our_data.pop() {
            their_data[read] = byte;
            read += 1;
        } else {
            break;
        }
    }

    read as i64
}

#[no_mangle]
pub unsafe extern "C" fn clap_ostream_write(
    ostream: *const clap_ostream,
    buffer: *const c_void,
    size: u64,
) -> i64 {
    if size == 0 || buffer.is_null() {
        return 0;
    }
    let our_data = &mut *((*ostream).ctx as *mut Vec<u8>);
    let their_data = std::slice::from_raw_parts(buffer as *const u8, size as usize);

    our_data.extend_from_slice(their_data);

    size as i64
}

#[no_mangle]
pub unsafe extern "C" fn clap_callback_events_try_push(
    list: *const clap_output_events,
    event: *const clap_event_header,
) -> bool {
    let buffer = (*list).ctx as *mut EventBuffer;

    let event_len = (*event).size as usize;

    let mut new_event: ClapEvent = zeroed();

    std::ptr::copy_nonoverlapping(
        event as *const u8,
        &mut new_event as *mut _ as *mut u8,
        event_len,
    );

    (*buffer).push(new_event).is_ok()
}

#[no_mangle]
pub unsafe extern "C" fn clap_callback_events_size(list: *const clap_input_events) -> u32 {
    let buffer = (*list).ctx as *const EventBuffer;
    (*buffer).len() as u32
}

#[no_mangle]
pub unsafe extern "C" fn clap_callback_events_get(
    list: *const clap_input_events,
    index: u32,
) -> *const clap_event_header {
    let buffer = (*list).ctx as *const EventBuffer;
    (*buffer)
        .as_slice()
        .get(index as usize)
        .map_or(std::ptr::null(), |event| {
            event as *const _ as *const clap_event_header
        })
}

#[no_mangle]
pub unsafe extern "C" fn clap_callback_log(
    _host: *const clap_host,
    _level: i32,
    message: *const c_char,
) {
    let message = CStr::from_ptr(message).to_string_lossy().into_owned();
    eprintln!("[CLAP] Log: {}", message);
}

#[no_mangle]
pub unsafe extern "C" fn clap_callback_thread_pool_request_exec(
    host: *const clap_host,
    num_tasks: u32,
) -> bool {
    let host_data = &*((*host).host_data as *const HostData);

    assert!(
        !host_data.plugin.is_null(),
        "CLAP plugin is not initialized"
    );
    let plugin = host_data.plugin;

    let task = Box::new(move |task_index: usize| {
        if let Some(pool) =
            get_extension::<clap_plugin_thread_pool>(host_data.plugin, CLAP_EXT_THREAD_POOL)
        {
            pool.exec.unwrap()(plugin, task_index as u32);
        }
    });

    #[cfg(feature = "future_thread_pool")]
    if let Some(handler) = host_data.host.thread_pool_handler {
        let tasks = (0..num_tasks)
            .into_iter()
            .map(|task_index| {
                let task = task.clone();
                async move {
                    task(task_index as usize);
                }
            })
            .collect::<Vec<_>>();

        handler(Box::new(async move {
            futures::future::join_all(tasks).await;
        }));
    }

    #[cfg(not(feature = "future_thread_pool"))]
    if let Some(handler) = host_data.host.thread_pool_handler {
        handler(task, num_tasks as usize);

        return true;
    }

    false
}

impl Drop for Clap {
    fn drop(&mut self) {
        unsafe {
            if !self.plugin.is_null() {
                if self.processing.load(Ordering::Acquire) {
                    // The audio thread can no longer reach this instance, so it is safe to stop
                    // processing from here.
                    (*self.plugin).stop_processing.unwrap()(self.plugin);
                    self.processing.store(false, Ordering::Release);
                }
                self.deactivate();
                (*self.plugin).destroy.unwrap()(self.plugin);
                self.plugin = std::ptr::null();
            }

            if !self.entry.is_null() {
                (*self.entry).deinit.unwrap()();
            }
            // `lib` is unloaded after this when the fields are dropped.
        }
    }
}

impl PluginInner for Clap {
    fn process(
        &mut self,
        inputs: &[crate::audio_bus::AudioBus<f32>],
        outputs: &mut [crate::audio_bus::AudioBus<f32>],
        events: Vec<crate::event::HostIssuedEvent>,
        process_details: &crate::ProcessDetails,
    ) {
        unsafe {
            if self.reconfigure_pending.load(Ordering::Acquire) {
                self.stop_processing();
            }

            if !self.processing.load(Ordering::Acquire)
                && (self.reconfigure_pending.load(Ordering::Acquire)
                    || !self.active.load(Ordering::Acquire)
                    || !self.start_processing())
            {
                for output in outputs.iter_mut() {
                    for channel in output.data.iter_mut() {
                        channel.fill(0.);
                    }
                }
                return;
            }

            let plugin = *self.plugin;

            self.process.frames_count = process_details.block_size as u32;
            self.process.steady_time = -1;
            self.process.transport = std::ptr::null();

            let mut input_pointers = HeaplessVec::<*mut f32, 16>::new();
            for input in inputs {
                for channel in input.data.iter() {
                    let _ = input_pointers.push(channel.as_ptr() as *mut f32);
                }
            }

            let inputs = clap_audio_buffer {
                data32: input_pointers.as_mut_ptr(),
                data64: std::ptr::null_mut(),
                channel_count: input_pointers.len() as u32,
                latency: 0,
                constant_mask: 0,
            };

            let mut output_pointers = HeaplessVec::<*mut f32, 16>::new();
            for output in outputs {
                for channel in output.data.iter() {
                    let _ = output_pointers.push(channel.as_ptr() as *mut f32);
                }
            }

            let mut outputs = clap_audio_buffer {
                data32: output_pointers.as_mut_ptr(),
                data64: std::ptr::null_mut(),
                channel_count: output_pointers.len() as u32,
                latency: 0,
                constant_mask: 0,
            };

            self.process.audio_inputs = &inputs as *const clap_audio_buffer;
            self.process.audio_outputs = &mut outputs as *mut clap_audio_buffer;

            self.process.audio_inputs_count = 1;
            self.process.audio_outputs_count = 1;

            self.in_events.clear();

            for event in events {
                let new_event = create_clap_event(event);

                let _ = self.in_events.push(new_event);
            }

            let in_events = clap_input_events {
                ctx: &self.in_events as *const EventBuffer as *mut c_void,
                size: Some(clap_callback_events_size),
                get: Some(clap_callback_events_get),
            };

            let out_events = clap_output_events {
                ctx: &mut self.out_events as *mut EventBuffer as *mut c_void,
                try_push: Some(clap_callback_events_try_push),
            };

            self.process.in_events = &in_events as *const clap_input_events;
            self.process.out_events = &out_events as *const clap_output_events;

            // self.process.in_events = &self.in_events as *const clap_input_events;

            plugin.process.unwrap()(self.plugin, &self.process);

            for out_event in self.out_events.iter() {
                match out_event.header.type_ {
                    CLAP_EVENT_PARAM_VALUE => {
                        let param_value = out_event.param_value;
                        let Some(index) = self.param_index_for_id(param_value.param_id) else {
                            continue;
                        };

                        self.host_data
                            .as_mut()
                            .unwrap()
                            .plugin_issued_events_producer
                            .try_push(PluginIssuedEvent::Parameter(
                                crate::parameter::ParameterUpdate {
                                    parameter_id: param_value.param_id as i32,
                                    parameter_index: index,
                                    current_value: param_value.value as f32,
                                    initial_value: param_value.value as f32,
                                    end_edit: false,
                                },
                            ))
                            .ok();
                    }
                    _ => {}
                }
            }

            self.in_events.clear();
            self.out_events.clear();
        }
    }

    fn set_preset_data(&mut self, mut data: Vec<u8>) -> Result<(), String> {
        ensure_main_thread("[CLAP] Clap::set_preset_data");
        unsafe {
            let Some(state) = get_extension::<clap_plugin_state>(self.plugin, CLAP_EXT_STATE)
            else {
                return Err("Plugin does not support state extension".to_string());
            };

            // See comment in `clap_istream_read`
            data.reverse();

            let stream = clap_istream {
                ctx: &mut data as *mut _ as *mut c_void,
                read: Some(clap_istream_read),
            };

            if !state.load.unwrap()(self.plugin, &stream) {
                return Err("Failed to save state".to_string());
            }

            Ok(())
        }
    }

    fn get_preset_data(&mut self) -> Result<Vec<u8>, String> {
        ensure_main_thread("[CLAP] Clap::set_preset_data");
        unsafe {
            let Some(state) = get_extension::<clap_plugin_state>(self.plugin, CLAP_EXT_STATE)
            else {
                return Err("Plugin does not support state extension".to_string());
            };

            let mut data = vec![];

            let stream = clap_ostream {
                ctx: &mut data as *mut _ as *mut c_void,
                write: Some(clap_ostream_write),
            };

            if !state.save.unwrap()(self.plugin, &stream) {
                return Err("Failed to save state".to_string());
            }

            Ok(data)
        }
    }

    fn get_preset_name(&mut self, id: i32) -> Result<String, String> {
        todo!()
    }

    fn set_preset(&mut self, id: i32) -> Result<(), String> {
        todo!()
    }

    fn get_parameter(&self, index: i32) -> crate::parameter::Parameter {
        unsafe {
            let Some(params) = get_extension::<clap_plugin_params>(self.plugin, CLAP_EXT_PARAMS)
            else {
                return zeroed();
            };

            // let count = params.count.unwrap()(self.plugin);

            let mut info: clap_param_info = zeroed();
            if !params.get_info.unwrap()(self.plugin, index as u32, &mut info) {
                return zeroed();
            }

            let mut value: f64 = 0.;
            if !params.get_value.unwrap()(self.plugin, info.id, &mut value) {
                // TODO: error
            }

            const VALUE_STRING_CAPACITY: usize = 256;
            let value_string = HeaplessString::<VALUE_STRING_CAPACITY>::new();

            if !params.value_to_text.unwrap()(
                self.plugin,
                info.id,
                value,
                value_string.data_raw() as *mut c_char,
                VALUE_STRING_CAPACITY as u32,
            ) {
                // TODO: error
            }

            crate::parameter::Parameter {
                id: info.id as i32,
                name: HeaplessString::from_str(
                    CStr::from_ptr(info.name.as_ptr()).to_str().unwrap(),
                )
                .unwrap(),
                index,
                value: value as f32,
                hidden: info.flags & CLAP_PARAM_IS_HIDDEN != 0,
                can_automate: info.flags & CLAP_PARAM_IS_AUTOMATABLE != 0,
                is_wrap_around: info.flags & CLAP_PARAM_IS_PERIODIC != 0,
                read_only: info.flags & CLAP_PARAM_IS_READONLY != 0,
                default_value: info.default_value as f32,
                formatted_value: value_string,
            }
        }
    }

    fn show_editor(
        &mut self,
        window_id: *mut std::ffi::c_void,
        window_id_type: WindowIDType,
    ) -> Result<(usize, usize), Error> {
        unsafe {
            crate::thread_check::ensure_main_thread("Clap::show_editor");

            let Some(gui) = get_extension::<clap_plugin_gui>(self.plugin, CLAP_EXT_GUI) else {
                return Err(Error {
                    message: "CLAP plugin does not support GUI extension".to_string(),
                });
            };

            let api = match window_id_type {
                WindowIDType::HWND => CLAP_WINDOW_API_WIN32,
                WindowIDType::XWNDX11 => CLAP_WINDOW_API_X11,
                WindowIDType::XWNDWayland => CLAP_WINDOW_API_WAYLAND,
                WindowIDType::NSView => CLAP_WINDOW_API_COCOA,
                _ => CLAP_WINDOW_API_X11,
            }
            .as_ptr();

            gui.create.unwrap()(self.plugin, api, false);

            let wind = clap_window {
                api,
                specific: std::mem::transmute(window_id),
            };

            gui.set_parent.unwrap()(self.plugin, &wind);

            gui.show.unwrap()(self.plugin);

            let mut w: u32 = 0;
            let mut h: u32 = 0;
            gui.get_size.unwrap()(self.plugin, &mut w, &mut h);

            Ok((w as usize, h as usize))
        }
    }

    fn hide_editor(&mut self) {
        unsafe {
            let Some(gui) = get_extension::<clap_plugin_gui>(self.plugin, CLAP_EXT_GUI) else {
                return;
            };

            let _ = gui.hide.unwrap()(self.plugin);
            gui.destroy.unwrap()(self.plugin);
        }
    }

    fn suspend(&mut self) {}

    fn resume(&mut self) {}

    fn get_io_configuration(&mut self) -> crate::audio_bus::IOConfigutaion {
        if is_thread_checking_enabled() && is_main_thread() {
            self.last_io_config = Some(self.get_current_io_configuration());
        }
        self.last_io_config.clone().unwrap()
    }

    fn get_latency(&mut self) -> crate::Samples {
        unsafe {
            let Some(latency) = get_extension::<clap_plugin_latency>(self.plugin, CLAP_EXT_LATENCY)
            else {
                return 0;
            };
            latency.get.unwrap()(self.plugin) as crate::Samples
        }
    }

    fn get_parameter_count(&self) -> usize {
        unsafe {
            let Some(params) = get_extension::<clap_plugin_params>(self.plugin, CLAP_EXT_PARAMS)
            else {
                return 0;
            };

            params.count.unwrap()(self.plugin) as usize
        }
    }

    fn change_sample_rate(&mut self, rate: crate::SampleRate) {
        if rate == 0 || rate == self.sample_rate {
            return;
        }
        self.sample_rate = rate;
        unsafe { self.request_reconfigure() };
    }

    fn change_block_size(&mut self, size: crate::BlockSize) {
        if size == 0 || size == self.block_size {
            return;
        }
        self.block_size = size;
        unsafe { self.request_reconfigure() };
    }

    fn editor_updates(&mut self) {
        unsafe { self.try_finish_reconfigure() };
    }

    fn set_track_details(&mut self, details: &crate::track::Track) {
        self.track_details = Some(details.clone());

        unsafe {
            if let Some(track_info) =
                get_extension::<clap_plugin_track_info>(self.plugin, CLAP_EXT_TRACK_INFO)
            {
                track_info.changed.unwrap()(self.plugin);
            }
        }
    }
}

unsafe fn create_clap_event(event: HostIssuedEvent) -> ClapEvent {
    let mut new_event: ClapEvent = zeroed();
    new_event.header.time = event.block_time as u32;

    if event.is_live {
        new_event.header.flags |= CLAP_EVENT_IS_LIVE;
    }

    const NOTE_ON: u8 = 0x90;
    const NOTE_OFF: u8 = 0x80;

    match event.event_type {
        crate::event::HostIssuedEventType::Midi(midi_event) => {
            match midi_event.midi_data[0] {
                NOTE_ON => {
                    new_event.note.header.type_ = CLAP_EVENT_NOTE_ON;
                    new_event.note.header.size = std::mem::size_of::<clap_event_note>() as u32;
                    new_event.note.port_index = event.bus_index as i16;
                    new_event.note.key = midi_event.midi_data[1] as i16;
                    new_event.note.velocity = midi_event.midi_data[2] as f64 / 127.;
                    new_event.note.note_id = midi_event.note_id;
                    new_event.note.channel = 0;
                }
                NOTE_OFF => {
                    new_event.note.header.type_ = CLAP_EVENT_NOTE_OFF;
                    new_event.note.header.size = std::mem::size_of::<clap_event_note>() as u32;
                    new_event.note.port_index = event.bus_index as i16;
                    new_event.note.key = midi_event.midi_data[1] as i16;
                    new_event.note.velocity = midi_event.midi_data[2] as f64 / 127.;
                    new_event.note.note_id = midi_event.note_id;
                    new_event.note.channel = 0;
                }
                // 0xE0 => {
                //     new_event._note_expression.header.type_ = CLAP_EVENT_NOTE_EXPRESSION;
                //     new_event._note_expression.header.size = std::mem::size_of::<clap_event_note>() as u32;
                //     new_event._note_expression.port_index = event.bus_index as i16;
                //     new_event._note_expression.key = -1;
                //     new_event._note_expression.note_id = -1;
                //     new_event._note_expression.value =
                // }
                _ => {
                    new_event.midi.header.type_ = CLAP_EVENT_MIDI;
                    new_event.midi.header.size = std::mem::size_of::<clap_event_midi>() as u32;
                    new_event.midi.port_index = event.bus_index as u16;
                    new_event.midi.data = midi_event.midi_data;
                }
            };
        }
        crate::event::HostIssuedEventType::Parameter(parameter_update) => {
            new_event.param_value.header.type_ = CLAP_EVENT_PARAM_VALUE;
            new_event.param_value.header.size =
                std::mem::size_of::<clap_event_param_value>() as u32;
            new_event.param_value.param_id = parameter_update.parameter_id as u32;
            new_event.param_value.value = parameter_update.current_value as f64;

            // There's a bunch of other stuff in `clap_event_param_value` that needs to
            // be looked at.
        }
        crate::event::HostIssuedEventType::NoteExpression {
            note_id,
            expression_type,
            value,
        } => {
            new_event._note_expression.header.type_ = CLAP_EVENT_NOTE_EXPRESSION;
            new_event._note_expression.header.size =
                std::mem::size_of::<clap_note_expression>() as u32;
            new_event._note_expression.port_index = event.bus_index as i16;
            new_event._note_expression.key = -1;
            new_event._note_expression.channel = -1;
            new_event._note_expression.note_id = note_id;
            new_event._note_expression.value = value as f64;
            new_event._note_expression.expression_id = match expression_type {
                crate::event::NoteExpressionType::Volume => CLAP_NOTE_EXPRESSION_VOLUME,
                crate::event::NoteExpressionType::Pan => CLAP_NOTE_EXPRESSION_PAN,
                crate::event::NoteExpressionType::Tuning => CLAP_NOTE_EXPRESSION_TUNING,
                crate::event::NoteExpressionType::Vibrato => CLAP_NOTE_EXPRESSION_VIBRATO,
                crate::event::NoteExpressionType::Expression => CLAP_NOTE_EXPRESSION_EXPRESSION,
                crate::event::NoteExpressionType::Brightness => CLAP_NOTE_EXPRESSION_BRIGHTNESS,
            }
        }
    }
    new_event
}
