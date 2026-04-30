#![allow(non_snake_case)]
//! This is implementing Minecraft's Angelia's GLSM RenderBackend for WGPU.
//! Think of this like zink, but from a slightly different GL State Manager to on top of WGPU.

use jni::errors::ThrowRuntimeExAndDefault;
use jni::objects::{JObject, ReleaseMode};
use jni::{bind_java_type, jni_mangle, sys::*, Env, EnvUnowned};
use pollster::FutureExt as _;
use raw_window_handle::{RawDisplayHandle, RawWindowHandle};
use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString};
use std::sync::{Mutex, MutexGuard, OnceLock};

const GL_CONTEXT_CORE_PROFILE_BIT: u32 = 0x00000001;

bind_java_type! {
	pub JCharSequence => java.lang.CharSequence,
	methods {
		fn to_string() -> JString,
	}
}

bind_java_type! {
	pub JFloatBuffer => java.nio.FloatBuffer,
	methods {
		fn put(value: jfloat) -> JFloatBuffer,
		fn get() -> jfloat,
		fn remaining() -> jint,
		fn array() -> jfloat[],
		fn rewind() -> JFloatBuffer,
	}
}

bind_java_type! {
	pub JShortBuffer => java.nio.ShortBuffer,
	methods {
		fn put(value: jshort) -> JShortBuffer,
		fn get() -> jshort,
		fn remaining() -> jint,
	}
}

bind_java_type! {
	pub JDoubleBuffer => java.nio.DoubleBuffer,
	methods {
		fn put(value: jdouble) -> JDoubleBuffer,
		fn get() -> jdouble,
		fn remaining() -> jint,
	}
}

bind_java_type! {
	pub JIntBuffer => java.nio.IntBuffer,
	methods {
		fn put(value: jint) -> JIntBuffer,
		fn remaining() -> jint,
		fn get() -> jint,
	}
}

bind_java_type! {
	pub JByteBuffer => java.nio.ByteBuffer,
	methods {
		fn put(value: jbyte) -> JByteBuffer,
		fn array() -> jbyte[],
		fn remaining() -> jint,
	}
}

bind_java_type! {
	pub LwjglDisplay => org.lwjglx.opengl.Display,
	methods {
		static fn get_window() -> jlong,
	},
}

bind_java_type! {
	pub SDLProperties => org.lwjgl.sdl.SDLProperties,
	methods {
		static fn nSDL_GetPointerProperty(props_id: jint, name_c_str: jlong, default_value: jlong) -> jlong,
		static fn nSDL_GetNumberProperty(props_id: jint, name_c_str: jlong, default_value: jlong) -> jlong,
	}
}

impl<'local> SDLProperties<'local> {
	pub fn get_pointer_property(env: &Env<'local>, props_id: u32, name: &CStr, default_value: u64) -> u64 {
		match Self::nSDL_GetPointerProperty(env, props_id as _, name.as_ptr() as _, default_value as _) {
			Ok(id) => id as _,
			Err(err) => panic!("SDL Window Handle unable to acquire properties from: {err:#?}"),
		}
	}

	pub fn get_number_property(env: &Env<'local>, props_id: u32, name: &CStr, default_value: u64) -> u64 {
		match Self::nSDL_GetNumberProperty(env, props_id as _, name.as_ptr() as _, default_value as _) {
			Ok(id) => id as _,
			Err(err) => panic!("SDL Window Handle unable to acquire properties from: {err:#?}"),
		}
	}
}

bind_java_type! {
	rust_type = SDLVideo,
	java_type = org.lwjgl.sdl.SDLVideo,

	methods {
		static fn SDL_GetWindowProperties(window_handle: jlong) -> jint,
		// These longs are int pointers, yes really, wtf java...
		static fn nSDL_GetWindowSizeInPixels(window_handle: jlong, width: jlong, height: jlong) -> jboolean,
	}
}

impl<'local> SDLVideo<'local> {
	pub fn get_window_size_in_pixels(env: &Env<'local>, window_handle: u64) -> Option<(u64, u64)> {
		let mut width: u64 = 0;
		let mut height: u64 = 0;
		// UNSAFE:  Java be breaking out safety invariants, and 'technically' every call to java
		// 'should' be `unsafe`, so... be careful instead, java is hell...
		match Self::nSDL_GetWindowSizeInPixels(
			env,
			window_handle as _,
			(&mut width) as *mut u64 as _,
			(&mut height) as *mut u64 as _,
		) {
			Ok(true) => Some((width, height)),
			Ok(false) => None,
			Err(err) => panic!("SDL Window Handle unable to acquire size from: {err:#?}"),
		}
	}

	// Returns the property structure ID
	pub fn get_window_properties(env: &Env<'local>, window_handle: u64) -> u32 {
		match Self::SDL_GetWindowProperties(env, window_handle as _) {
			Ok(id) => id as _,
			Err(err) => panic!("SDL Window Handle unable to acquire properties from: {err:#?}"),
		}
	}

	pub fn get_raw_handles(env: &Env<'local>, window: u64) -> (RawWindowHandle, RawDisplayHandle) {
		let props_id = Self::get_window_properties(env, window);

		// Helper to convert Rust string to C pointer
		let c_name = |s: &str| CString::new(s).expect("only support ansi strings");

		#[cfg(target_os = "windows")]
		{
			let hwnd_name = c_name("SDL.window.win32.hwnd");
			let hwnd = SDLProperties::get_pointer_property(env, props_id, &hwnd_name, 0);

			let hinstance_name = c_name("SDL.window.win32.instance");
			let hinstance = SDLProperties::get_pointer_property(env, props_id, &hinstance_name, 0);

			let mut win_handle =
				raw_window_handle::Win32WindowHandle::new(std::num::NonZeroIsize::new(hwnd as isize).unwrap());
			win_handle.hinstance = std::num::NonZeroIsize::new(hinstance as isize);

			let display_handle = raw_window_handle::Win32DisplayHandle::new();

			(
				RawWindowHandle::Win32(win_handle),
				RawDisplayHandle::Win32(display_handle),
			)
		}

		#[cfg(any(target_os = "linux", target_os = "freebsd"))]
		{
			// Check for Wayland first (common SDL3 default)
			let wl_surface_name = c_name("SDL.window.wayland.surface");
			let wl_surface = SDLProperties::get_pointer_property(env, props_id, &wl_surface_name, 0);

			if wl_surface != 0 {
				let wl_display_name = c_name("SDL.window.wayland.display");
				let wl_display = SDLProperties::get_pointer_property(env, props_id, &wl_display_name, 0);

				let win_handle = raw_window_handle::WaylandWindowHandle::new(
					std::ptr::NonNull::new(wl_surface as *mut _).expect("already confirmed not null"),
				);
				let display_handle = raw_window_handle::WaylandDisplayHandle::new(
					std::ptr::NonNull::new(wl_display as *mut _).expect("already confirmed not null"),
				);

				(
					RawWindowHandle::Wayland(win_handle),
					RawDisplayHandle::Wayland(display_handle),
				)
			} else {
				// Fallback to X11
				let x11_win_name = c_name("SDL.window.x11.window");
				let x11_window = SDLProperties::get_number_property(env, props_id, &x11_win_name, 0);

				let x11_disp_name = c_name("SDL.window.x11.display");
				let x11_display = SDLProperties::get_pointer_property(env, props_id, &x11_disp_name, 0);

				let win_handle = raw_window_handle::XlibWindowHandle::new(x11_window);
				let display_handle =
					raw_window_handle::XlibDisplayHandle::new(std::ptr::NonNull::new(x11_display as *mut _), 0);

				(
					RawWindowHandle::Xlib(win_handle),
					RawDisplayHandle::Xlib(display_handle),
				)
			}
		}

		#[cfg(target_os = "macos")]
		{
			let cocoa_win_name = c_name("SDL.window.cocoa.window");
			let ns_window = SDLProperties::get_pointer_property(env, props_id, &cocoa_win_name, 0);

			// wgpu requires the NSView, not NSWindow.
			// Need to get the `contentView` from the NSWindow manually, maybe using objc crate or
			// some valid selector maybe like: msg_send![ns_window, contentView]
			// I don't have anything apple so I can't test and figure out what to do.
			// Why can't lwjgl3 just give the display and window handles directly, why just the window...
			let ns_view = get_view_from_nswindow(ns_window);

			let mut win_handle = raw_window_handle::AppKitWindowHandle::new(
				std::ptr::NonNull::new(ns_view as *mut _).expect("should not return a null pointer"),
			);
			let display_handle = raw_window_handle::AppKitDisplayHandle::new();

			(
				RawWindowHandle::AppKit(win_handle),
				RawDisplayHandle::AppKit(display_handle),
			)
		}
	}
}

/// Represents the attachments of an OpenGL-style Framebuffer Object.
/// WGPU doesn't have FBOs directly, so map them to a collection of TextureViews.
#[derive(Debug)]
pub struct FramebufferData {
	pub color_attachments: HashMap<u32, wgpu::TextureView>,
	pub color_attachment_ids: HashMap<u32, u32>, // Tracks original GL Texture/Renderbuffer IDs
	pub depth_stencil_attachment: Option<wgpu::TextureView>,
	pub depth_stencil_attachment_id: Option<u32>, // Tracks original GL Texture/Renderbuffer ID
	pub width: u32,
	pub height: u32,
}

#[derive(Debug)]
pub struct BufferData {
	/// The actual WGPU buffer, if uploaded to GPU (recreated on resize).
	pub buffer: Option<wgpu::Buffer>,
	/// CPU-side shadow copy for reads, mapBuffer, and sub-data updates.
	pub data: Vec<u8>,
	/// WGPU usage flags the buffer was allocated with.
	pub usage: wgpu::BufferUsages,
	/// GL target this buffer was last bound to (informational).
	pub target: u32,
}

impl BufferData {
	/// Upload (or re-upload) `self.data` to `self.buffer`, recreating if size changed.
	pub fn upload(&mut self, device: &wgpu::Device, queue: &wgpu::Queue) {
		let need_recreate = self
			.buffer
			.as_ref()
			.map_or(true, |b| b.size() as usize != self.data.len());
		if need_recreate {
			self.buffer = Some(device.create_buffer(&wgpu::BufferDescriptor {
				label: None,
				size: self.data.len().max(4) as u64,
				usage: self.usage,
				mapped_at_creation: false,
			}));
		}
		if !self.data.is_empty() {
			queue.write_buffer(self.buffer.as_ref().unwrap(), 0, &self.data);
		}
	}
}

#[derive(Debug)]
pub struct TextureData {
	pub texture: Option<wgpu::Texture>,
	pub view: Option<wgpu::TextureView>,
	pub target: u32,
	pub min_filter: u32,
	pub mag_filter: u32,
	pub wrap_s: u32,
	pub wrap_t: u32,
	pub wrap_r: u32,
	pub min_lod: f32,
	pub max_lod: f32,
	pub lod_bias: f32,
}

impl Default for TextureData {
	fn default() -> Self {
		Self {
			texture: None,
			view: None,
			target: 0,
			min_filter: glow::NEAREST_MIPMAP_LINEAR,
			mag_filter: glow::LINEAR,
			wrap_s: glow::REPEAT,
			wrap_t: glow::REPEAT,
			wrap_r: glow::REPEAT,
			min_lod: -1000.0,
			max_lod: 1000.0,
			lod_bias: 0.0,
		}
	}
}

/// Per-attribute state within a VAO.
#[derive(Debug, Clone)]
pub struct VertexAttribState {
	pub enabled: bool,
	pub size: u32,  // 1..4
	pub type_: u32, // GL type enum (GL_FLOAT, GL_INT, etc.)
	pub normalized: bool,
	pub integer: bool, // true for vertexAttribIPointer
	pub stride: u32,
	pub offset: u64, // byte offset (from pointer or relativeoffset)
	pub divisor: u32,
	pub binding_index: u32, // DSA-style binding point
}

impl Default for VertexAttribState {
	fn default() -> Self {
		Self {
			enabled: false,
			size: 4,
			type_: glow::FLOAT,
			normalized: false,
			integer: false,
			stride: 0,
			offset: 0,
			divisor: 0,
			binding_index: 0,
		}
	}
}

/// Per-binding-point state within a VAO (DSA-style).
#[derive(Debug, Clone, Default)]
pub struct VertexBindingState {
	pub buffer: u32,
	pub offset: u64,
	pub stride: u32,
}

/// Represents an OpenGL Vertex Array Object (VAO).
#[derive(Debug, Default)]
pub struct VertexArrayData {
	pub attribs: [VertexAttribState; 16],
	pub bindings: [VertexBindingState; 16],
	pub element_array_buffer: u32,
}

#[derive(Debug, Clone)]
pub struct SamplerParams {
	pub min_filter: u32,
	pub mag_filter: u32,
	pub wrap_s: u32,
	pub wrap_t: u32,
	pub wrap_r: u32,
	pub min_lod: f32,
	pub max_lod: f32,
	pub compare_mode: u32,
	pub compare_func: u32,
	pub max_anisotropy: f32,
}

impl Default for SamplerParams {
	fn default() -> Self {
		Self {
			min_filter: glow::NEAREST_MIPMAP_LINEAR,
			mag_filter: glow::LINEAR,
			wrap_s: glow::REPEAT,
			wrap_t: glow::REPEAT,
			wrap_r: glow::REPEAT,
			min_lod: -1000.0,
			max_lod: 1000.0,
			compare_mode: 0,
			compare_func: glow::LEQUAL,
			max_anisotropy: 1.0,
		}
	}
}

pub struct ShaderData {
	pub stage: wgpu::naga::ShaderStage,
	pub source: String,
	pub orig_source: String,
	pub module: Option<wgpu::naga::Module>,
	pub compile_status: bool,
	pub info_log: String,
	pub skip_geometry_shader: bool,
}

pub struct ProgramData {
	pub attached_shaders: Vec<u32>,
	pub is_linked: bool,
	pub vs_module: Option<wgpu::ShaderModule>,
	pub fs_module: Option<wgpu::ShaderModule>,
	pub info_log: String,
	pub uniform_locations: HashMap<String, jint>,
	pub next_uniform_location: jint,
	pub active_uniforms: Vec<(String, jint, u32)>, // name, size, type
	pub attrib_locations: HashMap<String, jint>,
	/// Pending uniform values keyed by location, stored as raw bytes.
	/// Flushed to GPU uniform buffers before draw calls.
	pub uniform_data: HashMap<jint, Vec<u8>>,
}

/// Placeholder for a key that uniquely identifies a WGPU RenderPipeline.
/// This will eventually contain all the OpenGL state that influences pipeline creation.
#[derive(Debug, PartialEq, Eq, Hash)]
pub struct PipelineStateKey {
	// TODO: Add fields for shader program, vertex format, blend state, depth/stencil state, etc.
	pub program_id: u32,
	pub stencil_front_func: u32,
	pub stencil_back_func: u32,
	pub stencil_front_read_mask: u32,
	pub stencil_back_read_mask: u32,
	pub stencil_front_write_mask: u32,
	pub stencil_back_write_mask: u32,
	pub stencil_front_op_sfail: u32,
	pub stencil_back_op_sfail: u32,
	pub stencil_front_op_dpfail: u32,
	pub stencil_back_op_dpfail: u32,
	pub stencil_front_op_dppass: u32,
	pub stencil_back_op_dppass: u32,
	// ...
}

/// Placeholder for a key that uniquely identifies a WGPU BindGroup.
/// This will eventually contain all the OpenGL resources bound to a specific set.
#[derive(Debug, PartialEq, Eq, Hash)]
pub struct BindGroupKey {
	// TODO: Add fields for bound textures, samplers, uniform buffers, etc.
	pub textures: [u32; 32], // Example: IDs of bound textures
	                         // ...
}

#[derive(Clone, Copy, Debug)]
pub struct BlendConfig {
	pub src_rgb: u32,
	pub dst_rgb: u32,
	pub src_alpha: u32,
	pub dst_alpha: u32,
	pub mode_rgb: u32,
	pub mode_alpha: u32,
}

impl Default for BlendConfig {
	fn default() -> Self {
		Self {
			src_rgb: glow::ONE,
			dst_rgb: glow::ZERO,
			src_alpha: glow::ONE,
			dst_alpha: glow::ZERO,
			mode_rgb: glow::FUNC_ADD,
			mode_alpha: glow::FUNC_ADD,
		}
	}
}

pub struct WgpuState {
	pub instance: wgpu::Instance,
	pub adapter: wgpu::Adapter,
	pub window_handle: u64,
	pub device: wgpu::Device,
	pub queue: wgpu::Queue,
	pub size: (u64, u64),
	pub surface: wgpu::Surface<'static>,
	pub surface_format: wgpu::TextureFormat,
	pub adapter_limits: wgpu::Limits,
	pub adapter_info: wgpu::AdapterInfo,
	pub adapter_downlevel_caps: wgpu::DownlevelCapabilities,

	// Current frame fields
	pub current_encoder: Option<wgpu::CommandEncoder>,

	// Object Mappings (OpenGL ID -> WGPU Object)
	pub buffers: HashMap<u32, BufferData>,
	pub next_buffer_id: u32,
	// Current buffer bindings per GL target
	pub bound_array_buffer: u32,
	pub bound_element_array_buffer: u32,
	pub bound_uniform_buffer: u32,
	pub bound_shader_storage_buffer: u32,
	pub bound_copy_read_buffer: u32,
	pub bound_copy_write_buffer: u32,
	pub bound_pixel_pack_buffer: u32,
	pub bound_pixel_unpack_buffer: u32,
	// Per-index UBO/SSBO bindings (index -> buffer id)
	pub uniform_buffer_bindings: HashMap<u32, u32>,
	pub shader_storage_bindings: HashMap<u32, u32>,
	// Mapped buffer: target -> (buffer_id, staging Vec<u8>)
	pub mapped_buffers: HashMap<u32, (u32, Vec<u8>)>,
	pub textures: HashMap<u32, TextureData>,
	pub next_texture_id: u32,
	pub fbos: HashMap<u32, FramebufferData>,
	pub next_fbo_id: u32,
	pub vaos: HashMap<u32, VertexArrayData>,
	pub next_vao_id: u32,
	pub shaders: HashMap<u32, ShaderData>,
	pub next_shader_id: u32,
	pub programs: HashMap<u32, ProgramData>,
	pub next_program_id: u32,
	pub samplers: HashMap<u32, SamplerParams>,
	pub next_sampler_id: u32,
	pub bound_samplers: [u32; 32], // per texture unit -> sampler id
	pub pack_alignment: u32,
	pub unpack_alignment: u32,

	// OpenGL State Tracking
	pub bound_read_fbo: u32, // 0 for default framebuffer
	pub bound_draw_fbo: u32, // 0 for default framebuffer
	pub bound_program: u32,
	pub bound_vao: u32,
	pub active_texture_unit: u32,
	pub bound_textures: [u32; 32],              // Max texture units, stores GL texture ID
	pub current_vertex_attribs: [[f32; 4]; 32], // Static vertex attributes
	pub stencil_front_func: u32,
	pub stencil_back_func: u32,
	pub stencil_front_ref: i32,
	pub stencil_back_ref: i32,
	pub stencil_front_read_mask: u32,
	pub stencil_back_read_mask: u32,
	pub stencil_front_write_mask: u32,
	pub stencil_back_write_mask: u32,
	pub stencil_front_op_sfail: u32,
	pub stencil_back_op_sfail: u32,
	pub stencil_front_op_dpfail: u32,
	pub stencil_back_op_dpfail: u32,
	pub stencil_front_op_dppass: u32,
	pub stencil_back_op_dppass: u32,
	pub gl_error: u32,
	pub enabled_caps: HashSet<u32>,
	pub enabled_caps_i: HashSet<(u32, u32)>,
	pub viewport: (i32, i32, u32, u32),
	pub depth_range: (f32, f32),
	pub scissor: (i32, i32, u32, u32),
	pub clear_color: wgpu::Color,
	pub clear_depth: f32,
	pub clear_stencil: u32,
	pub blend_configs: [BlendConfig; 8],
	pub blend_color: wgpu::Color,
	pub depth_func: u32,
	pub depth_write_enabled: bool,
	pub color_mask_r: bool,
	pub color_mask_g: bool,
	pub color_mask_b: bool,
	pub color_mask_a: bool,
	pub cull_face_mode: u32,
	pub front_face_mode: u32,
	pub polygon_mode: u32,
	pub polygon_offset_factor: f32,
	pub polygon_offset_units: f32,

	// WGPU specific caches
	pub pipeline_cache: HashMap<PipelineStateKey, wgpu::RenderPipeline>,
	pub bind_group_cache: HashMap<BindGroupKey, wgpu::BindGroup>,
}

impl WgpuState {
	pub fn new(env: &Env) -> WgpuState {
		let window_handle = LwjglDisplay::get_window(env).expect("get_window") as u64;
		let (raw_window_handle, raw_display_handle) = SDLVideo::get_raw_handles(env, window_handle);
		let size = SDLVideo::get_window_size_in_pixels(env, window_handle)
			.expect("window has no size, it should always have a size");

		let instance = wgpu::Instance::default();

		let adapter = instance
			.request_adapter(&wgpu::RequestAdapterOptions::default())
			.block_on()
			.expect("error loading gpu adapter");
		let (device, queue) = adapter
			.request_device(&wgpu::DeviceDescriptor::default())
			.block_on()
			.expect("error acquiring gpu adapter");

		let surface = unsafe {
			instance.create_surface_unsafe(wgpu::SurfaceTargetUnsafe::RawHandle {
				raw_display_handle: Some(raw_display_handle),
				raw_window_handle,
			})
		}
		.expect("error creating surface");
		let cap = surface.get_capabilities(&adapter);
		let surface_format = cap.formats[0];
		let adapter_limits = adapter.limits();
		let adapter_info = adapter.get_info();
		let adapter_downlevel_caps = adapter.get_downlevel_capabilities();

		let state = WgpuState {
			instance,
			adapter,
			window_handle,
			device,
			queue,
			size,
			surface,
			surface_format,
			adapter_limits,
			adapter_info,
			adapter_downlevel_caps,

			// Initialize new fields
			current_encoder: None, // Will be created at the start of a frame

			buffers: HashMap::new(),
			next_buffer_id: 1,
			bound_array_buffer: 0,
			bound_element_array_buffer: 0,
			bound_uniform_buffer: 0,
			bound_shader_storage_buffer: 0,
			bound_copy_read_buffer: 0,
			bound_copy_write_buffer: 0,
			bound_pixel_pack_buffer: 0,
			bound_pixel_unpack_buffer: 0,
			uniform_buffer_bindings: HashMap::new(),
			shader_storage_bindings: HashMap::new(),
			mapped_buffers: HashMap::new(),
			textures: HashMap::new(),
			next_texture_id: 1,
			fbos: HashMap::new(),
			next_fbo_id: 1,
			vaos: HashMap::new(),
			next_vao_id: 1,
			shaders: HashMap::new(),
			next_shader_id: 1,
			programs: HashMap::new(),
			next_program_id: 1,
			samplers: HashMap::new(),
			next_sampler_id: 1,
			bound_samplers: [0; 32],
			pack_alignment: 4,
			unpack_alignment: 4,

			bound_read_fbo: 0, // Default framebuffer
			bound_draw_fbo: 0, // Default framebuffer
			bound_program: 0,
			bound_vao: 0,
			active_texture_unit: 0,
			bound_textures: [0; 32], // All texture units initially unbound
			current_vertex_attribs: [[0.0, 0.0, 0.0, 1.0]; 32],
			stencil_front_func: glow::ALWAYS,
			stencil_back_func: glow::ALWAYS,
			stencil_front_ref: 0,
			stencil_back_ref: 0,
			stencil_front_read_mask: !0, // All 1s
			stencil_back_read_mask: !0,
			stencil_front_write_mask: !0, // All 1s
			stencil_back_write_mask: !0,
			stencil_front_op_sfail: glow::KEEP,
			stencil_back_op_sfail: glow::KEEP,
			stencil_front_op_dpfail: glow::KEEP,
			stencil_back_op_dpfail: glow::KEEP,
			stencil_front_op_dppass: glow::KEEP,
			stencil_back_op_dppass: glow::KEEP,
			gl_error: glow::NO_ERROR,
			enabled_caps: HashSet::new(),
			enabled_caps_i: HashSet::new(),
			viewport: (0, 0, size.0 as u32, size.1 as u32),
			depth_range: (0.0, 1.0),
			scissor: (0, 0, size.0 as u32, size.1 as u32),
			clear_color: wgpu::Color {
				r: 0.0,
				g: 0.0,
				b: 0.0,
				a: 0.0,
			},
			clear_depth: 1.0,
			clear_stencil: 0,
			blend_configs: [BlendConfig::default(); 8],
			blend_color: wgpu::Color::TRANSPARENT,
			depth_func: glow::LESS,
			depth_write_enabled: true,
			color_mask_r: true,
			color_mask_g: true,
			color_mask_b: true,
			color_mask_a: true,
			cull_face_mode: glow::BACK,
			front_face_mode: glow::CCW,
			polygon_mode: glow::FILL,
			polygon_offset_factor: 0.0,
			polygon_offset_units: 0.0,

			pipeline_cache: HashMap::new(),
			bind_group_cache: HashMap::new(),
		};

		// Configure surface for the first time
		// state.configure_surface(); // This will need the actual window size, which we have now.

		println!("Initialized WGPU state");

		state
	}
}

static WGPU: OnceLock<Mutex<WgpuState>> = OnceLock::new();

/// Gets a mutable reference to the global WGPU state, initializing it if not already done, don't
/// hold the lock too long.
pub fn wgpu_init(env: &Env) -> MutexGuard<'static, WgpuState> {
	WGPU.get_or_init(|| Mutex::new(WgpuState::new(env)))
		.lock()
		.expect("WGPU lock is poisoned!")
}

/// Gets a mutable reference to the global WGPU state with the lock, don't hold the lock too long.
pub fn wgpu() -> MutexGuard<'static, WgpuState> {
	WGPU.get()
		.expect("WGPU state is not yet constructed")
		.lock()
		.expect("WGPU lock is poisoned!")
}

//--------------------
//--- JNI Mappings ---
//--------------------

// @Override public native void flush();
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn flush<'local>(_unowned_env: EnvUnowned<'local>, _this: JObject<'local>) {
	let mut state = wgpu();
	// Submit any pending command encoder
	if let Some(encoder) = state.current_encoder.take() {
		state.queue.submit(std::iter::once(encoder.finish()));
	}
	// Poll the device to process submitted work
	state
		.device
		.poll(wgpu::PollType::Wait {
			submission_index: None,
			timeout: None,
		})
		.unwrap();
}

#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn init<'local>(mut unowned_env: EnvUnowned<'local>, _this: JObject<'local>) {
	unowned_env
		.with_env(|env| {
			// Just to ensure it exists by this point
			let _wgpu = wgpu_init(env);
			Ok::<(), jni::errors::Error>(())
		})
		.resolve::<ThrowRuntimeExAndDefault>()
}

#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn has_context<'local>(mut unowned_env: EnvUnowned<'local>, _this: JObject<'local>) -> jboolean {
	// Enforce this exists at this point at least...
	unowned_env
		.with_env(|env| {
			let _wgpu = wgpu_init(env);
			// TODO:  Figure out what this call is even for and what it's used for to maybe do something
			//        better here...?
			Ok::<jboolean, jni::errors::Error>(true)
		})
		.resolve::<ThrowRuntimeExAndDefault>()
}

// @Override public native int getMinGLSLVersion();
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend", "getMinGLSLVersion")]
pub fn get_min_glsl_version<'local>(_unowned_env: EnvUnowned<'local>, _this: JObject<'local>) -> jint {
	// This isn't actual the minimum, it's the "wanted", can still get less...
	460 // 330
}

// @Override public native void enable(int cap);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn enable<'local>(_unowned_env: EnvUnowned<'local>, _this: JObject<'local>, cap: jint) {
	let mut state = wgpu();
	state.enabled_caps.insert(cap as u32);
}

// @Override public native void enablei(int cap, int index);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn enablei<'local>(_unowned_env: EnvUnowned<'local>, _this: JObject<'local>, cap: jint, index: jint) {
	let mut state = wgpu();
	state.enabled_caps_i.insert((cap as u32, index as u32));
}

// @Override public native void disable(int cap);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn disable<'local>(_unowned_env: EnvUnowned<'local>, _this: JObject<'local>, cap: jint) {
	let mut state = wgpu();
	state.enabled_caps.remove(&(cap as u32));
}

// @Override public native void disablei(int cap, int index);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn disablei<'local>(_unowned_env: EnvUnowned<'local>, _this: JObject<'local>, cap: jint, index: jint) {
	let mut state = wgpu();
	state.enabled_caps_i.remove(&(cap as u32, index as u32));
}

// @Override public native void blendFuncSeparatei(int buf, int srcRGB, int dstRGB, int srcAlpha, int dstAlpha);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn blend_func_separatei<'local>(
	_unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	buf: jint,
	src_rgb: jint,
	dst_rgb: jint,
	src_alpha: jint,
	dst_alpha: jint,
) {
	let mut state = wgpu();
	let idx = buf as usize;
	if idx < state.blend_configs.len() {
		state.blend_configs[idx].src_rgb = src_rgb as u32;
		state.blend_configs[idx].dst_rgb = dst_rgb as u32;
		state.blend_configs[idx].src_alpha = src_alpha as u32;
		state.blend_configs[idx].dst_alpha = dst_alpha as u32;
	}
}

// @Override public native void blendFunc(int sfactor, int dfactor);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn blend_func<'local>(_unowned_env: EnvUnowned<'local>, _this: JObject<'local>, sfactor: jint, dfactor: jint) {
	let mut state = wgpu();
	for config in &mut state.blend_configs {
		config.src_rgb = sfactor as u32;
		config.dst_rgb = dfactor as u32;
		config.src_alpha = sfactor as u32;
		config.dst_alpha = dfactor as u32;
	}
}

// @Override public native void blendFuncSeparate(int srcRGB, int dstRGB, int srcAlpha, int dstAlpha);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn blend_func_separate<'local>(
	_unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	src_rgb: jint,
	dst_rgb: jint,
	src_alpha: jint,
	dst_alpha: jint,
) {
	let mut state = wgpu();
	for config in &mut state.blend_configs {
		config.src_rgb = src_rgb as u32;
		config.dst_rgb = dst_rgb as u32;
		config.src_alpha = src_alpha as u32;
		config.dst_alpha = dst_alpha as u32;
	}
}

// @Override public native void blendEquation(int mode);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn blend_equation<'local>(_unowned_env: EnvUnowned<'local>, _this: JObject<'local>, mode: jint) {
	let mut state = wgpu();
	for config in &mut state.blend_configs {
		config.mode_rgb = mode as u32;
		config.mode_alpha = mode as u32;
	}
}

// @Override public native void blendEquationSeparate(int modeRGB, int modeAlpha);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn blend_equation_separate<'local>(
	_unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	mode_rgb: jint,
	mode_alpha: jint,
) {
	let mut state = wgpu();
	for config in &mut state.blend_configs {
		config.mode_rgb = mode_rgb as u32;
		config.mode_alpha = mode_alpha as u32;
	}
}

// @Override public native void blendColor(float red, float green, float blue, float alpha);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn blend_color<'local>(
	_unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	red: jfloat,
	green: jfloat,
	blue: jfloat,
	alpha: jfloat,
) {
	let mut state = wgpu();
	state.blend_color = wgpu::Color {
		r: red as f64,
		g: green as f64,
		b: blue as f64,
		a: alpha as f64,
	};
}

// @Override public native void depthFunc(int func);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn depth_func<'local>(_unowned_env: EnvUnowned<'local>, _this: JObject<'local>, func: jint) {
	let mut state = wgpu();
	state.depth_func = func as u32;
}

// @Override public native void depthMask(boolean flag);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn depth_mask<'local>(_unowned_env: EnvUnowned<'local>, _this: JObject<'local>, flag: jboolean) {
	let mut state = wgpu();
	state.depth_write_enabled = flag;
}

// @Override public native void colorMask(boolean red, boolean green, boolean blue, boolean alpha);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn color_mask<'local>(
	_unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	red: jboolean,
	green: jboolean,
	blue: jboolean,
	alpha: jboolean,
) {
	let mut state = wgpu();
	state.color_mask_r = red;
	state.color_mask_g = green;
	state.color_mask_b = blue;
	state.color_mask_a = alpha;
}

// @Override public native void cullFace(int mode);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn cull_face<'local>(_unowned_env: EnvUnowned<'local>, _this: JObject<'local>, mode: jint) {
	let mut state = wgpu();
	state.cull_face_mode = mode as u32;
}

// @Override public native void frontFace(int mode);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn front_face<'local>(_unowned_env: EnvUnowned<'local>, _this: JObject<'local>, mode: jint) {
	let mut state = wgpu();
	state.front_face_mode = mode as u32;
}

// @Override public native void polygonMode(int face, int mode);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn polygon_mode<'local>(_unowned_env: EnvUnowned<'local>, _this: JObject<'local>, _face: jint, mode: jint) {
	let mut state = wgpu();
	state.polygon_mode = mode as u32;
}

// @Override public native void polygonOffset(float factor, float units);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn polygon_offset<'local>(_unowned_env: EnvUnowned<'local>, _this: JObject<'local>, factor: jfloat, units: jfloat) {
	let mut state = wgpu();
	state.polygon_offset_factor = factor;
	state.polygon_offset_units = units;
}

#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn stencil_func<'local>(
	_unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	func: jint,
	ref_: jint,
	mask: jint,
) {
	let mut state = wgpu();
	state.stencil_front_func = func as u32;
	state.stencil_back_func = func as u32;
	state.stencil_front_ref = ref_;
	state.stencil_back_ref = ref_;
	state.stencil_front_read_mask = mask as u32;
	state.stencil_back_read_mask = mask as u32;
}

#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn stencil_op<'local>(
	_unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	sfail: jint,
	dpfail: jint,
	dppass: jint,
) {
	let mut state = wgpu();
	state.stencil_front_op_sfail = sfail as u32;
	state.stencil_back_op_sfail = sfail as u32;
	state.stencil_front_op_dpfail = dpfail as u32;
	state.stencil_back_op_dpfail = dpfail as u32;
	state.stencil_front_op_dppass = dppass as u32;
	state.stencil_back_op_dppass = dppass as u32;
}

#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn stencil_mask<'local>(_unowned_env: EnvUnowned<'local>, _this: JObject<'local>, mask: jint) {
	let mut state = wgpu();
	state.stencil_front_write_mask = mask as u32;
	state.stencil_back_write_mask = mask as u32;
}

#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn stencil_func_separate<'local>(
	_unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	face: jint,
	func: jint,
	ref_: jint,
	mask: jint,
) {
	let mut state = wgpu();
	let face = face as u32;
	if face == glow::FRONT || face == glow::FRONT_AND_BACK {
		state.stencil_front_func = func as u32;
		state.stencil_front_ref = ref_;
		state.stencil_front_read_mask = mask as u32;
	}
	if face == glow::BACK || face == glow::FRONT_AND_BACK {
		state.stencil_back_func = func as u32;
		state.stencil_back_ref = ref_;
		state.stencil_back_read_mask = mask as u32;
	}
}

#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn stencil_op_separate<'local>(
	_unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	face: jint,
	sfail: jint,
	dpfail: jint,
	dppass: jint,
) {
	let mut state = wgpu();
	let face = face as u32;
	if face == glow::FRONT || face == glow::FRONT_AND_BACK {
		state.stencil_front_op_sfail = sfail as u32;
		state.stencil_front_op_dpfail = dpfail as u32;
		state.stencil_front_op_dppass = dppass as u32;
	}
	if face == glow::BACK || face == glow::FRONT_AND_BACK {
		state.stencil_back_op_sfail = sfail as u32;
		state.stencil_back_op_dpfail = dpfail as u32;
		state.stencil_back_op_dppass = dppass as u32;
	}
}

#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn stencil_mask_separate<'local>(_unowned_env: EnvUnowned<'local>, _this: JObject<'local>, face: jint, mask: jint) {
	let mut state = wgpu();
	let face = face as u32;
	if face == glow::FRONT || face == glow::FRONT_AND_BACK {
		state.stencil_front_write_mask = mask as u32;
	}
	if face == glow::BACK || face == glow::FRONT_AND_BACK {
		state.stencil_back_write_mask = mask as u32;
	}
}

// @Override public native void viewport(int x, int y, int width, int height);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn viewport<'local>(
	_unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	x: jint,
	y: jint,
	width: jint,
	height: jint,
) {
	let mut state = wgpu();
	state.viewport = (x, y, width.max(0) as u32, height.max(0) as u32);
}

// @Override public native void depthRange(double nearVal, double farVal);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn depth_range<'local>(
	_unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	near_val: jdouble,
	far_val: jdouble,
) {
	let mut state = wgpu();
	state.depth_range = (near_val as f32, far_val as f32);
}

// @Override public native void scissor(int x, int y, int width, int height);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn scissor<'local>(
	_unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	x: jint,
	y: jint,
	width: jint,
	height: jint,
) {
	let mut state = wgpu();
	state.scissor = (x, y, width.max(0) as u32, height.max(0) as u32);
}

// @Override public native void clearColor(float red, float green, float blue, float alpha);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn clear_color<'local>(
	_unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	red: jfloat,
	green: jfloat,
	blue: jfloat,
	alpha: jfloat,
) {
	let mut state = wgpu();
	state.clear_color = wgpu::Color {
		r: red as f64,
		g: green as f64,
		b: blue as f64,
		a: alpha as f64,
	};
}

// @Override public native void clearDepth(double depth);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn clear_depth<'local>(_unowned_env: EnvUnowned<'local>, _this: JObject<'local>, depth: jdouble) {
	let mut state = wgpu();
	state.clear_depth = depth as f32;
}

// @Override public native void clearStencil(int s);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn clear_stencil<'local>(_unowned_env: EnvUnowned<'local>, _this: JObject<'local>, s: jint) {
	let mut state = wgpu();
	state.clear_stencil = s as u32;
}

// @Override public native void clear(int mask);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn clear<'local>(_unowned_env: EnvUnowned<'local>, _this: JObject<'local>, mask: jint) {
	// TODO: Proper WGPU clear requires starting a RenderPass on the currently bound FBO (or surface)
	// with LoadOp::Clear and immediately dropping it. Stubbed until surface handling exists...
	println!("WGPU Stub: clear(mask: {})", mask);
}

// @Override public native void drawElements(int mode, int count, int type, long indices);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn draw_elements<'local>(
	_unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	mode: jint,
	count: jint,
	type_: jint,
	indices: jlong,
) {
	// TODO: Full implementation requires:
	// 1. Look up or create a RenderPipeline from current state (program, VAO layout, depth/blend/cull)
	// 2. Create BindGroups for uniforms and textures
	// 3. Begin a RenderPass on the current framebuffer
	// 4. Set vertex/index buffers from the bound VAO
	// 5. Issue draw_indexed(count, 1, indices_offset, 0, 0)
	//
	// For now, just record the state for debugging.
	let state = wgpu();
	let index_format = match type_ as u32 {
		glow::UNSIGNED_BYTE => "u8(upcast to u16)",
		glow::UNSIGNED_SHORT => "u16",
		glow::UNSIGNED_INT => "u32",
		_ => "unknown",
	};
	println!(
		"WGPU Stub: drawElements(mode=0x{:X}, count={}, type={}, indices_offset={}, program={}, vao={})",
		mode, count, index_format, indices, state.bound_program, state.bound_vao
	);
}

// @Override public native int genTextures();
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend", "genTextures", "()I")]
pub fn gen_texture<'local>(_unowned_env: EnvUnowned<'local>, _this: JObject<'local>) -> jint {
	let mut state = wgpu();
	let id = state.next_texture_id;
	state.next_texture_id += 1;
	state.textures.insert(id, TextureData::default());
	id as jint
}

// @Override public native void genTextures(IntBuffer textures);
#[allow(private_interfaces)]
#[jni_mangle(
	"com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend",
	"genTextures",
	"(Ljava/nio/IntBuffer;)V"
)]
pub fn gen_textures_buffer<'local>(mut unowned_env: EnvUnowned<'local>, _this: JObject<'local>, textures: JIntBuffer) {
	unowned_env
		.with_env(|env| -> jni::errors::Result<()> {
			let count = textures.remaining(env)?;
			let mut state = wgpu();
			for _ in 0..count {
				let id = state.next_texture_id;
				state.next_texture_id += 1;
				state.textures.insert(id, TextureData::default());
				textures.put(env, id as jint)?;
			}
			Ok(())
		})
		.resolve::<ThrowRuntimeExAndDefault>();
}

// @Override public native void deleteTextures(int texture);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn delete_textures<'local>(_unowned_env: EnvUnowned<'local>, _this: JObject<'local>, texture: jint) {
	if texture == 0 {
		return;
	}
	let mut state = wgpu();
	state.textures.remove(&(texture as u32));
	for bound in state.bound_textures.iter_mut() {
		if *bound == texture as u32 {
			*bound = 0;
		}
	}
}

// @Override public native void bindTexture(int target, int texture);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn bind_texture<'local>(_unowned_env: EnvUnowned<'local>, _this: JObject<'local>, target: jint, texture: jint) {
	let mut state = wgpu();
	let unit = state.active_texture_unit as usize;
	if unit < state.bound_textures.len() {
		state.bound_textures[unit] = texture as u32;
	}

	if texture != 0 {
		if let Some(tex_data) = state.textures.get_mut(&(texture as u32)) {
			if tex_data.target == 0 {
				tex_data.target = target as u32;
			}
		}
	}
}

// @Override public native void activeTexture(int texture);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn active_texture<'local>(_unowned_env: EnvUnowned<'local>, _this: JObject<'local>, texture: jint) {
	let mut state = wgpu();
	if texture as u32 >= glow::TEXTURE0 && (texture as u32) < glow::TEXTURE0 + 32 {
		state.active_texture_unit = (texture as u32) - glow::TEXTURE0;
	}
}

fn gl_format_to_wgpu(internal_format: u32, format: u32, type_: u32) -> Option<wgpu::TextureFormat> {
	match (format, type_) {
		(glow::RGBA, glow::UNSIGNED_BYTE) => Some(wgpu::TextureFormat::Rgba8Unorm),
		(glow::RGB, glow::UNSIGNED_BYTE) => Some(wgpu::TextureFormat::Rgba8Unorm), // Padded RGB
		(glow::BGRA, glow::UNSIGNED_BYTE) => Some(wgpu::TextureFormat::Bgra8Unorm),
		// (glow::BGRA, glow::UNSIGNED_INT_8_8_8_8_REV) => Some(wgpu::TextureFormat::Bgra8Unorm),
		(glow::DEPTH_COMPONENT, glow::UNSIGNED_SHORT) => Some(wgpu::TextureFormat::Depth16Unorm),
		(glow::DEPTH_COMPONENT, glow::UNSIGNED_INT) => Some(wgpu::TextureFormat::Depth32Float),
		(glow::DEPTH_COMPONENT, glow::FLOAT) => Some(wgpu::TextureFormat::Depth32Float),
		(glow::DEPTH_STENCIL, glow::UNSIGNED_INT_24_8) => Some(wgpu::TextureFormat::Depth24PlusStencil8),
		(glow::ALPHA, glow::UNSIGNED_BYTE) => Some(wgpu::TextureFormat::R8Unorm),
		_ => {
			println!(
				"Warning: Unmapped texture format! internal: 0x{internal_format:X}, format: 0x{format:X}, type: 0x{type_:X}"
			);
			Some(wgpu::TextureFormat::Rgba8Unorm)
		}
	}
}

fn tex_image_2d_inner(
	state: &mut WgpuState,
	texture_id: u32,
	target: u32,
	level: i32,
	internal_format: i32,
	width: i32,
	height: i32,
	_border: i32,
	format: u32,
	type_: u32,
	pixels: Option<&[u8]>,
) {
	if texture_id == 0 {
		return;
	}

	let wgpu_format =
		gl_format_to_wgpu(internal_format as u32, format, type_).unwrap_or(wgpu::TextureFormat::Rgba8Unorm);
	let mut padded_pixels = Vec::new();

	let pixels = if format == glow::RGB && type_ == glow::UNSIGNED_BYTE {
		if let Some(p) = pixels {
			padded_pixels.reserve((width * height * 4) as usize);
			for chunk in p.chunks(3) {
				padded_pixels.push(chunk[0]);
				padded_pixels.push(chunk.get(1).copied().unwrap_or(0));
				padded_pixels.push(chunk.get(2).copied().unwrap_or(0));
				padded_pixels.push(255);
			}
			Some(padded_pixels.as_slice())
		} else {
			pixels
		}
	} else {
		pixels
	};

	let size = wgpu::Extent3d {
		width: width.max(1) as u32,
		height: height.max(1) as u32,
		depth_or_array_layers: 1,
	};

	if level == 0 {
		let mip_level_count = ((width.max(height) as f32).log2().floor() as u32 + 1).max(1);

		let texture = state.device.create_texture(&wgpu::TextureDescriptor {
			label: Some(&format!("Texture {}", texture_id)),
			size,
			mip_level_count,
			sample_count: 1,
			dimension: wgpu::TextureDimension::D2,
			format: wgpu_format,
			usage: wgpu::TextureUsages::TEXTURE_BINDING
				| wgpu::TextureUsages::COPY_DST
				| wgpu::TextureUsages::RENDER_ATTACHMENT,
			view_formats: &[],
		});

		let view = texture.create_view(&wgpu::TextureViewDescriptor::default());

		if let Some(tex_data) = state.textures.get_mut(&texture_id) {
			tex_data.texture = Some(texture);
			tex_data.view = Some(view);
			tex_data.target = target;
		}
	}

	if let Some(p) = pixels
		&& let Some(tex_data) = state.textures.get(&texture_id)
		&& let Some(tex) = &tex_data.texture
	{
		let bytes_per_pixel = match wgpu_format {
			wgpu::TextureFormat::Rgba8Unorm | wgpu::TextureFormat::Bgra8Unorm => 4,
			wgpu::TextureFormat::Depth16Unorm => 2,
			wgpu::TextureFormat::Depth32Float | wgpu::TextureFormat::Depth24PlusStencil8 => 4,
			wgpu::TextureFormat::R8Unorm => 1,
			_ => 4,
		};

		// Ensure don't write out of bounds for the current mip level
		let current_width = (size.width >> level).max(1);
		let current_height = (size.height >> level).max(1);

		let bytes_per_row = current_width * bytes_per_pixel;

		if level as u32 >= tex.mip_level_count() {
			println!(
				"Warning: Attempted to write to mip level {} but texture only has {} levels",
				level,
				tex.mip_level_count()
			);
			return;
		}

		state.queue.write_texture(
			wgpu::TexelCopyTextureInfo {
				texture: tex,
				mip_level: level as u32,
				origin: wgpu::Origin3d::ZERO,
				aspect: wgpu::TextureAspect::All,
			},
			p,
			wgpu::TexelCopyBufferLayout {
				offset: 0,
				bytes_per_row: Some(bytes_per_row),
				rows_per_image: Some(current_height),
			},
			wgpu::Extent3d {
				width: current_width,
				height: current_height,
				depth_or_array_layers: 1,
			},
		);
	}
}

fn tex_image_2d_impl(
	state: &mut WgpuState,
	target: u32,
	level: i32,
	internal_format: i32,
	width: i32,
	height: i32,
	border: i32,
	format: u32,
	type_: u32,
	pixels: Option<&[u8]>,
) {
	let unit = state.active_texture_unit as usize;
	if unit >= state.bound_textures.len() {
		return;
	}
	let texture_id = state.bound_textures[unit];
	tex_image_2d_inner(
		state,
		texture_id,
		target,
		level,
		internal_format,
		width,
		height,
		border,
		format,
		type_,
		pixels,
	);
}

fn get_buffer_bytes<'a>(env: &Env<'a>, buffer: &JObject<'a>) -> jni::errors::Result<Option<&'a [u8]>> {
	if buffer.is_null() {
		return Ok(None);
	}
	let byte_buffer = unsafe { jni::objects::JByteBuffer::from_raw(env, buffer.as_raw()) };
	let ptr = env.get_direct_buffer_address(&byte_buffer)?;
	let cap = env.get_direct_buffer_capacity(&byte_buffer)?;
	if ptr.is_null() || cap == 0 {
		return Ok(None);
	}
	let slice = unsafe { std::slice::from_raw_parts(ptr, cap as usize) };
	Ok(Some(slice))
}

// @Override public native void texImage2D(int target, int level, int internalFormat, int width, int height, int border, int format, int type, ByteBuffer pixels);
#[jni_mangle(
	"com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend",
	"texImage2D",
	"(IIIIIIIILjava/nio/ByteBuffer;)V"
)]
pub fn tex_image_2d_byte_buffer<'local>(
	mut unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	target: jint,
	level: jint,
	internal_format: jint,
	width: jint,
	height: jint,
	border: jint,
	format: jint,
	type_: jint,
	pixels: JByteBuffer,
) {
	unowned_env
		.with_env(|env| -> jni::errors::Result<()> {
			let p = get_buffer_bytes(env, &pixels.into())?;
			let mut state = wgpu();
			tex_image_2d_impl(
				&mut state,
				target as u32,
				level,
				internal_format,
				width,
				height,
				border,
				format as u32,
				type_ as u32,
				p,
			);
			Ok(())
		})
		.resolve::<ThrowRuntimeExAndDefault>();
}

// @Override public native void texImage2D(int target, int level, int internalFormat, int width, int height, int border, int format, int type, DoubleBuffer pixels);
#[jni_mangle(
	"com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend",
	"texImage2D",
	"(IIIIIIIILjava/nio/DoubleBuffer;)V"
)]
pub fn tex_image_2d_double_buffer<'local>(
	mut unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	target: jint,
	level: jint,
	internal_format: jint,
	width: jint,
	height: jint,
	border: jint,
	format: jint,
	type_: jint,
	pixels: JDoubleBuffer,
) {
	unowned_env
		.with_env(|env| -> jni::errors::Result<()> {
			let p = get_buffer_bytes(env, &pixels.into())?;
			let mut state = wgpu();
			tex_image_2d_impl(
				&mut state,
				target as u32,
				level,
				internal_format,
				width,
				height,
				border,
				format as u32,
				type_ as u32,
				p,
			);
			Ok(())
		})
		.resolve::<ThrowRuntimeExAndDefault>();
}

// @Override public native void texImage2D(int target, int level, int internalFormat, int width, int height, int border, int format, int type, FloatBuffer pixels);
#[jni_mangle(
	"com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend",
	"texImage2D",
	"(IIIIIIIILjava/nio/FloatBuffer;)V"
)]
pub fn tex_image_2d_float_buffer<'local>(
	mut unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	target: jint,
	level: jint,
	internal_format: jint,
	width: jint,
	height: jint,
	border: jint,
	format: jint,
	type_: jint,
	pixels: JFloatBuffer,
) {
	unowned_env
		.with_env(|env| -> jni::errors::Result<()> {
			let p = get_buffer_bytes(env, &pixels.into())?;
			let mut state = wgpu();
			tex_image_2d_impl(
				&mut state,
				target as u32,
				level,
				internal_format,
				width,
				height,
				border,
				format as u32,
				type_ as u32,
				p,
			);
			Ok(())
		})
		.resolve::<ThrowRuntimeExAndDefault>();
}

// @Override public native void texImage2D(int target, int level, int internalFormat, int width, int height, int border, int format, int type, IntBuffer pixels);
#[jni_mangle(
	"com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend",
	"texImage2D",
	"(IIIIIIIILjava/nio/IntBuffer;)V"
)]
pub fn tex_image_2d_int_buffer<'local>(
	mut unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	target: jint,
	level: jint,
	internal_format: jint,
	width: jint,
	height: jint,
	border: jint,
	format: jint,
	type_: jint,
	pixels: JIntBuffer,
) {
	unowned_env
		.with_env(|env| -> jni::errors::Result<()> {
			let p = get_buffer_bytes(env, &pixels.into())?;
			let mut state = wgpu();
			tex_image_2d_impl(
				&mut state,
				target as u32,
				level,
				internal_format,
				width,
				height,
				border,
				format as u32,
				type_ as u32,
				p,
			);
			Ok(())
		})
		.resolve::<ThrowRuntimeExAndDefault>();
}

// @Override public native void texImage2D(int target, int level, int internalFormat, int width, int height, int border, int format, int type, long pixelBufferOffset);
#[jni_mangle(
	"com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend",
	"texImage2D",
	"(IIIIIIIIJ)V"
)]
pub fn tex_image_2d_offset<'local>(
	_unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	target: jint,
	level: jint,
	internal_format: jint,
	width: jint,
	height: jint,
	border: jint,
	format: jint,
	type_: jint,
	_pixel_buffer_offset: jlong,
) {
	let mut state = wgpu();
	tex_image_2d_impl(
		&mut state,
		target as u32,
		level,
		internal_format,
		width,
		height,
		border,
		format as u32,
		type_ as u32,
		None,
	);
}

fn tex_sub_image_2d_inner(
	state: &mut WgpuState,
	texture_id: u32,
	_target: u32,
	level: i32,
	xoffset: i32,
	yoffset: i32,
	width: i32,
	height: i32,
	format: u32,
	type_: u32,
	pixels: Option<&[u8]>,
) {
	if texture_id == 0 {
		return;
	}

	let mut padded_pixels = Vec::new();

	let pixels = if format == glow::RGB && type_ == glow::UNSIGNED_BYTE {
		if let Some(p) = pixels {
			padded_pixels.reserve((width * height * 4) as usize);
			for chunk in p.chunks(3) {
				padded_pixels.push(chunk[0]);
				padded_pixels.push(chunk.get(1).copied().unwrap_or(0));
				padded_pixels.push(chunk.get(2).copied().unwrap_or(0));
				padded_pixels.push(255);
			}
			Some(padded_pixels.as_slice())
		} else {
			pixels
		}
	} else {
		pixels
	};

	if let Some(p) = pixels
		&& let Some(tex_data) = state.textures.get(&texture_id)
		&& let Some(tex) = &tex_data.texture
	{
		let bytes_per_pixel = match tex.format() {
			wgpu::TextureFormat::Rgba8Unorm | wgpu::TextureFormat::Bgra8Unorm => 4,
			wgpu::TextureFormat::Depth16Unorm => 2,
			wgpu::TextureFormat::Depth32Float | wgpu::TextureFormat::Depth24PlusStencil8 => 4,
			wgpu::TextureFormat::R8Unorm => 1,
			_ => 4,
		};

		let bytes_per_row = (width.max(1) as u32) * bytes_per_pixel;
		let current_height = height.max(1) as u32;

		if level as u32 >= tex.mip_level_count() {
			println!(
				"Warning: Attempted to write to mip level {} but texture only has {} levels",
				level,
				tex.mip_level_count()
			);
			return;
		}

		state.queue.write_texture(
			wgpu::TexelCopyTextureInfo {
				texture: tex,
				mip_level: level as u32,
				origin: wgpu::Origin3d {
					x: xoffset.max(0) as u32,
					y: yoffset.max(0) as u32,
					z: 0,
				},
				aspect: wgpu::TextureAspect::All,
			},
			p,
			wgpu::TexelCopyBufferLayout {
				offset: 0,
				bytes_per_row: Some(bytes_per_row),
				rows_per_image: Some(current_height),
			},
			wgpu::Extent3d {
				width: width.max(1) as u32,
				height: current_height,
				depth_or_array_layers: 1,
			},
		);
	}
}

fn tex_sub_image_2d_impl(
	state: &mut WgpuState,
	target: u32,
	level: i32,
	xoffset: i32,
	yoffset: i32,
	width: i32,
	height: i32,
	format: u32,
	type_: u32,
	pixels: Option<&[u8]>,
) {
	let unit = state.active_texture_unit as usize;
	if unit >= state.bound_textures.len() {
		return;
	}
	let texture_id = state.bound_textures[unit];
	tex_sub_image_2d_inner(
		state, texture_id, target, level, xoffset, yoffset, width, height, format, type_, pixels,
	);
}

// @Override public native void texSubImage2D(int target, int level, int xoffset, int yoffset, int width, int height, int format, int type, ByteBuffer pixels);
#[jni_mangle(
	"com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend",
	"texSubImage2D",
	"(IIIIIIIILjava/nio/ByteBuffer;)V"
)]
pub fn tex_sub_image_2d_byte_buffer<'local>(
	mut unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	target: jint,
	level: jint,
	xoffset: jint,
	yoffset: jint,
	width: jint,
	height: jint,
	format: jint,
	type_: jint,
	pixels: JByteBuffer,
) {
	unowned_env
		.with_env(|env| -> jni::errors::Result<()> {
			let p = get_buffer_bytes(env, &pixels.into())?;
			let mut state = wgpu();
			tex_sub_image_2d_impl(
				&mut state,
				target as u32,
				level,
				xoffset,
				yoffset,
				width,
				height,
				format as u32,
				type_ as u32,
				p,
			);
			Ok(())
		})
		.resolve::<ThrowRuntimeExAndDefault>();
}

// @Override public native void texSubImage2D(int target, int level, int xoffset, int yoffset, int width, int height, int format, int type, IntBuffer pixels);
#[jni_mangle(
	"com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend",
	"texSubImage2D",
	"(IIIIIIIILjava/nio/IntBuffer;)V"
)]
pub fn tex_sub_image_2d_int_buffer<'local>(
	mut unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	target: jint,
	level: jint,
	xoffset: jint,
	yoffset: jint,
	width: jint,
	height: jint,
	format: jint,
	type_: jint,
	pixels: JIntBuffer,
) {
	unowned_env
		.with_env(|env| -> jni::errors::Result<()> {
			let p = get_buffer_bytes(env, &pixels.into())?;
			let mut state = wgpu();
			tex_sub_image_2d_impl(
				&mut state,
				target as u32,
				level,
				xoffset,
				yoffset,
				width,
				height,
				format as u32,
				type_ as u32,
				p,
			);
			Ok(())
		})
		.resolve::<ThrowRuntimeExAndDefault>();
}

fn update_texture_parameter(
	state: &mut WgpuState,
	target: u32,
	pname: u32,
	param_int: Option<i32>,
	param_float: Option<f32>,
) {
	let unit = state.active_texture_unit as usize;
	if unit >= state.bound_textures.len() {
		return;
	}
	let texture_id = state.bound_textures[unit];
	if texture_id == 0 {
		return;
	}
	if let Some(tex_data) = state.textures.get_mut(&texture_id)
		&& (tex_data.target == 0 || tex_data.target == target)
	{
		tex_data.target = target;
		match pname {
			glow::TEXTURE_MIN_FILTER => {
				if let Some(p) = param_int {
					tex_data.min_filter = p as u32;
				} else if let Some(p) = param_float {
					tex_data.min_filter = p as u32;
				}
			}
			glow::TEXTURE_MAG_FILTER => {
				if let Some(p) = param_int {
					tex_data.mag_filter = p as u32;
				} else if let Some(p) = param_float {
					tex_data.mag_filter = p as u32;
				}
			}
			glow::TEXTURE_WRAP_S => {
				if let Some(p) = param_int {
					tex_data.wrap_s = p as u32;
				} else if let Some(p) = param_float {
					tex_data.wrap_s = p as u32;
				}
			}
			glow::TEXTURE_WRAP_T => {
				if let Some(p) = param_int {
					tex_data.wrap_t = p as u32;
				} else if let Some(p) = param_float {
					tex_data.wrap_t = p as u32;
				}
			}
			glow::TEXTURE_WRAP_R => {
				if let Some(p) = param_int {
					tex_data.wrap_r = p as u32;
				} else if let Some(p) = param_float {
					tex_data.wrap_r = p as u32;
				}
			}
			glow::TEXTURE_MIN_LOD => {
				if let Some(p) = param_float {
					tex_data.min_lod = p;
				} else if let Some(p) = param_int {
					tex_data.min_lod = p as f32;
				}
			}
			glow::TEXTURE_MAX_LOD => {
				if let Some(p) = param_float {
					tex_data.max_lod = p;
				} else if let Some(p) = param_int {
					tex_data.max_lod = p as f32;
				}
			}
			glow::TEXTURE_LOD_BIAS => {
				if let Some(p) = param_float {
					tex_data.lod_bias = p;
				} else if let Some(p) = param_int {
					tex_data.lod_bias = p as f32;
				}
			}
			_ => {}
		}
	}
}

// @Override public native void texParameteri(int target, int pname, int param);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn tex_parameteri<'local>(
	_unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	target: jint,
	pname: jint,
	param: jint,
) {
	let mut state = wgpu();
	update_texture_parameter(&mut state, target as u32, pname as u32, Some(param), None);
}

// @Override public native void texParameterf(int target, int pname, float param);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn tex_parameterf<'local>(
	_unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	target: jint,
	pname: jint,
	param: jfloat,
) {
	let mut state = wgpu();
	update_texture_parameter(&mut state, target as u32, pname as u32, None, Some(param));
}

// @Override public native void texParameteriv(int target, int pname, IntBuffer params);
#[jni_mangle(
	"com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend",
	"texParameteriv",
	"(IILjava/nio/IntBuffer;)V"
)]
pub fn tex_parameteriv<'local>(
	mut unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	target: jint,
	pname: jint,
	params: JIntBuffer,
) {
	unowned_env
		.with_env(|env| -> jni::errors::Result<()> {
			let param = params.get(env)?;
			let mut state = wgpu();
			update_texture_parameter(&mut state, target as u32, pname as u32, Some(param), None);
			Ok(())
		})
		.resolve::<ThrowRuntimeExAndDefault>();
}

// @Override public native void texParameterfv(int target, int pname, FloatBuffer params);
#[jni_mangle(
	"com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend",
	"texParameterfv",
	"(IILjava/nio/FloatBuffer;)V"
)]
pub fn tex_parameterfv<'local>(
	mut unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	target: jint,
	pname: jint,
	params: JFloatBuffer,
) {
	unowned_env
		.with_env(|env| -> jni::errors::Result<()> {
			let param = params.get(env)?;
			let mut state = wgpu();
			update_texture_parameter(&mut state, target as u32, pname as u32, None, Some(param));
			Ok(())
		})
		.resolve::<ThrowRuntimeExAndDefault>();
}

fn get_texture_parameter_i(state: &WgpuState, _target: u32, pname: u32) -> i32 {
	let unit = state.active_texture_unit as usize;
	if unit >= state.bound_textures.len() {
		return 0;
	}
	let texture_id = state.bound_textures[unit];
	if texture_id == 0 {
		return 0;
	}
	if let Some(tex_data) = state.textures.get(&texture_id) {
		match pname {
			glow::TEXTURE_MIN_FILTER => tex_data.min_filter as i32,
			glow::TEXTURE_MAG_FILTER => tex_data.mag_filter as i32,
			glow::TEXTURE_WRAP_S => tex_data.wrap_s as i32,
			glow::TEXTURE_WRAP_T => tex_data.wrap_t as i32,
			glow::TEXTURE_WRAP_R => tex_data.wrap_r as i32,
			_ => 0,
		}
	} else {
		0
	}
}

fn get_texture_parameter_f(state: &WgpuState, target: u32, pname: u32) -> f32 {
	let unit = state.active_texture_unit as usize;
	if unit >= state.bound_textures.len() {
		return 0.0;
	}
	let texture_id = state.bound_textures[unit];
	if texture_id == 0 {
		return 0.0;
	}
	if let Some(tex_data) = state.textures.get(&texture_id) {
		match pname {
			glow::TEXTURE_MIN_LOD => tex_data.min_lod,
			glow::TEXTURE_MAX_LOD => tex_data.max_lod,
			glow::TEXTURE_LOD_BIAS => tex_data.lod_bias,
			_ => get_texture_parameter_i(state, target, pname) as f32,
		}
	} else {
		0.0
	}
}

// @Override public native int getTexParameteri(int target, int pname);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn get_tex_parameteri<'local>(
	_unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	target: jint,
	pname: jint,
) -> jint {
	let state = wgpu();
	get_texture_parameter_i(&state, target as u32, pname as u32)
}

// @Override public native float getTexParameterf(int target, int pname);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn get_tex_parameterf<'local>(
	_unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	target: jint,
	pname: jint,
) -> jfloat {
	let state = wgpu();
	get_texture_parameter_f(&state, target as u32, pname as u32)
}

// @Override public native int getTexLevelParameteri(int target, int level, int pname);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn get_tex_level_parameteri<'local>(
	_unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	_target: jint,
	level: jint,
	pname: jint,
) -> jint {
	let state = wgpu();
	let unit = state.active_texture_unit as usize;
	if unit >= state.bound_textures.len() {
		return 0;
	}
	let texture_id = state.bound_textures[unit];
	if texture_id == 0 {
		return 0;
	}
	if let Some(tex_data) = state.textures.get(&texture_id) {
		if let Some(tex) = &tex_data.texture {
			match pname as u32 {
				glow::TEXTURE_WIDTH => (tex.width() >> level).max(1) as jint,
				glow::TEXTURE_HEIGHT => (tex.height() >> level).max(1) as jint,
				glow::TEXTURE_DEPTH => (tex.depth_or_array_layers() >> level).max(1) as jint,
				_ => 0,
			}
		} else {
			0
		}
	} else {
		0
	}
}

// @Override public native void generateMipmap(int target);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn generate_mipmap<'local>(_unowned_env: EnvUnowned<'local>, _this: JObject<'local>, _target: jint) {
	// TODO: WGPU doesn't have a built-in mipmap generator like GL.
	// For now this is a no-op; mipmaps would need a compute/blit pass.
	println!("Warning: generateMipmap called but not yet implemented for WGPU");
}

// @Override public native void pixelStorei(int pname, int param);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn pixel_storei<'local>(_unowned_env: EnvUnowned<'local>, _this: JObject<'local>, pname: jint, param: jint) {
	let mut state = wgpu();
	match pname as u32 {
		glow::PACK_ALIGNMENT => state.pack_alignment = param as u32,
		glow::UNPACK_ALIGNMENT => state.unpack_alignment = param as u32,
		_ => todo!("unhandled pixelStorei(0x{pname:X}, 0x{param:X})"),
	}
}

// @Override public native int genSamplers();
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn gen_samplers<'local>(_unowned_env: EnvUnowned<'local>, _this: JObject<'local>) -> jint {
	let mut state = wgpu();
	let id = state.next_sampler_id;
	state.next_sampler_id += 1;
	state.samplers.insert(id, SamplerParams::default());
	id as jint
}

// @Override public native void deleteSamplers(int sampler);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn delete_samplers<'local>(_unowned_env: EnvUnowned<'local>, _this: JObject<'local>, sampler: jint) {
	let mut state = wgpu();
	state.samplers.remove(&(sampler as u32));
}

// @Override public native void bindSampler(int unit, int sampler);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn bind_sampler<'local>(_unowned_env: EnvUnowned<'local>, _this: JObject<'local>, unit: jint, sampler: jint) {
	let mut state = wgpu();
	let unit = unit as usize;
	if unit < state.bound_samplers.len() {
		state.bound_samplers[unit] = sampler as u32;
	}
}

// @Override public native void samplerParameteri(int sampler, int pname, int param);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn sampler_parameteri<'local>(
	_unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	sampler: jint,
	pname: jint,
	param: jint,
) {
	let mut state = wgpu();
	if let Some(s) = state.samplers.get_mut(&(sampler as u32)) {
		match pname as u32 {
			glow::TEXTURE_MIN_FILTER => s.min_filter = param as u32,
			glow::TEXTURE_MAG_FILTER => s.mag_filter = param as u32,
			glow::TEXTURE_WRAP_S => s.wrap_s = param as u32,
			glow::TEXTURE_WRAP_T => s.wrap_t = param as u32,
			glow::TEXTURE_WRAP_R => s.wrap_r = param as u32,
			glow::TEXTURE_COMPARE_MODE => s.compare_mode = param as u32,
			glow::TEXTURE_COMPARE_FUNC => s.compare_func = param as u32,
			_ => todo!("Unhandled samplerParameteri({sampler}, 0x{pname:X}, 0x{param:X})"),
		}
	}
}

// @Override public native void samplerParameterf(int sampler, int pname, float param);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn sampler_parameterf<'local>(
	_unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	sampler: jint,
	pname: jint,
	param: jfloat,
) {
	let mut state = wgpu();
	if let Some(s) = state.samplers.get_mut(&(sampler as u32)) {
		match pname as u32 {
			glow::TEXTURE_MIN_LOD => s.min_lod = param,
			glow::TEXTURE_MAX_LOD => s.max_lod = param,
			glow::TEXTURE_MAX_ANISOTROPY_EXT => s.max_anisotropy = param,
			_ => todo!("Unhandled samplerParameterf({sampler}, 0x{pname:X}, {param})"),
		}
	}
}

// @Override public native int genFramebuffers();
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn gen_framebuffers<'local>(_unowned_env: EnvUnowned<'local>, _this: JObject<'local>) -> jint {
	let mut state = wgpu();
	let id = state.next_fbo_id;
	state.next_fbo_id += 1;
	state.fbos.insert(
		id,
		FramebufferData {
			color_attachments: HashMap::new(),
			color_attachment_ids: HashMap::new(),
			depth_stencil_attachment: None,
			depth_stencil_attachment_id: None,
			width: 0,
			height: 0,
		},
	);
	id as jint
}

// @Override public native void deleteFramebuffers(int framebuffer);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn delete_framebuffers<'local>(_unowned_env: EnvUnowned<'local>, _this: JObject<'local>, framebuffer: jint) {
	let mut state = wgpu();
	let id = framebuffer as u32;
	state.fbos.remove(&id);
	if state.bound_read_fbo == id {
		state.bound_read_fbo = 0;
	}
	if state.bound_draw_fbo == id {
		state.bound_draw_fbo = 0;
	}
}

// @Override public native void bindFramebuffer(int target, int framebuffer);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn bind_framebuffer<'local>(
	_unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	target: jint,
	framebuffer: jint,
) {
	let mut state = wgpu();
	let id = framebuffer as u32;
	if target as u32 == glow::FRAMEBUFFER {
		state.bound_read_fbo = id;
		state.bound_draw_fbo = id;
	} else if target as u32 == glow::READ_FRAMEBUFFER {
		state.bound_read_fbo = id;
	} else if target as u32 == glow::DRAW_FRAMEBUFFER {
		state.bound_draw_fbo = id;
	}
}

fn attach_texture_to_fbo(state: &mut WgpuState, target: u32, attachment: u32, texture: u32, level: i32) {
	let fbo_id = if target == glow::READ_FRAMEBUFFER {
		state.bound_read_fbo
	} else {
		state.bound_draw_fbo
	};

	if fbo_id == 0 {
		return;
	}

	let (tex_view, tex_dim) = if texture != 0 {
		if let Some(tex_data) = state.textures.get(&texture) {
			if let Some(tex) = &tex_data.texture {
				let view_desc = wgpu::TextureViewDescriptor {
					label: Some(&format!("FBO Attachment View (Tex: {})", texture)),
					format: Some(tex.format()),
					dimension: Some(wgpu::TextureViewDimension::D2),
					aspect: wgpu::TextureAspect::All,
					base_mip_level: level as u32,
					mip_level_count: Some(1),
					base_array_layer: 0,
					array_layer_count: Some(1),
					usage: Some(wgpu::TextureUsages::RENDER_ATTACHMENT),
				};
				(Some(tex.create_view(&view_desc)), Some((tex.width(), tex.height())))
			} else {
				(None, None)
			}
		} else {
			(None, None)
		}
	} else {
		(None, None)
	};

	if let Some(fbo) = state.fbos.get_mut(&fbo_id) {
		if let Some((w, h)) = tex_dim {
			if fbo.width == 0 {
				fbo.width = w;
				fbo.height = h;
			}
		}
		if attachment >= glow::COLOR_ATTACHMENT0 && attachment <= glow::COLOR_ATTACHMENT31 {
			if let Some(view) = tex_view {
				fbo.color_attachments.insert(attachment, view);
				fbo.color_attachment_ids.insert(attachment, texture);
			} else {
				fbo.color_attachments.remove(&attachment);
				fbo.color_attachment_ids.remove(&attachment);
			}
		} else if attachment == glow::DEPTH_ATTACHMENT
			|| attachment == glow::STENCIL_ATTACHMENT
			|| attachment == glow::DEPTH_STENCIL_ATTACHMENT
		{
			fbo.depth_stencil_attachment = tex_view;
			if texture != 0 {
				fbo.depth_stencil_attachment_id = Some(texture);
			} else {
				fbo.depth_stencil_attachment_id = None;
			}
		}
	}
}

// @Override public native void framebufferTexture2D(int target, int attachment, int textarget, int texture, int level);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn framebuffer_texture_2d<'local>(
	_unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	target: jint,
	attachment: jint,
	_textarget: jint,
	texture: jint,
	level: jint,
) {
	let mut state = wgpu();
	attach_texture_to_fbo(&mut state, target as u32, attachment as u32, texture as u32, level);
}

// @Override public native void framebufferTexture(int target, int attachment, int texture, int level);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn framebuffer_texture<'local>(
	_unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	target: jint,
	attachment: jint,
	texture: jint,
	level: jint,
) {
	let mut state = wgpu();
	attach_texture_to_fbo(&mut state, target as u32, attachment as u32, texture as u32, level);
}

// @Override public native int checkFramebufferStatus(int target);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn check_framebuffer_status<'local>(
	_unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	target: jint,
) -> jint {
	let state = wgpu();
	let fbo_id = if target as u32 == glow::READ_FRAMEBUFFER {
		state.bound_read_fbo
	} else {
		state.bound_draw_fbo
	};
	if fbo_id == 0 {
		return glow::FRAMEBUFFER_COMPLETE as jint;
	}
	if let Some(fbo) = state.fbos.get(&fbo_id) {
		if fbo.color_attachments.is_empty() && fbo.depth_stencil_attachment.is_none() {
			return glow::FRAMEBUFFER_INCOMPLETE_MISSING_ATTACHMENT as jint;
		}
		return glow::FRAMEBUFFER_COMPLETE as jint;
	}
	glow::FRAMEBUFFER_UNSUPPORTED as jint
}

#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn get_framebuffer_attachment_parameteri<'local>(
	_unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	target: jint,
	attachment: jint,
	pname: jint,
) -> jint {
	let state = wgpu();

	let fbo_id = if target as u32 == glow::READ_FRAMEBUFFER {
		state.bound_read_fbo
	} else {
		// glow::DRAW_FRAMEBUFFER or glow::FRAMEBUFFER
		state.bound_draw_fbo
	};

	let is_default_fbo = fbo_id == 0;
	let attachment_u32 = attachment as u32;

	match pname as u32 {
		glow::FRAMEBUFFER_ATTACHMENT_OBJECT_TYPE => {
			if is_default_fbo {
				glow::FRAMEBUFFER_DEFAULT as jint
			} else if let Some(fbo) = state.fbos.get(&fbo_id) {
				match attachment_u32 {
					glow::DEPTH_ATTACHMENT | glow::STENCIL_ATTACHMENT | glow::DEPTH_STENCIL_ATTACHMENT => {
						if fbo.depth_stencil_attachment.is_some() {
							glow::TEXTURE as jint
						} else {
							glow::NONE as jint
						}
					}
					a if a >= glow::COLOR_ATTACHMENT0 && fbo.color_attachments.contains_key(&a) => {
						glow::TEXTURE as jint
					}
					_ => glow::NONE as jint,
				}
			} else {
				glow::NONE as jint
			}
		}
		glow::FRAMEBUFFER_ATTACHMENT_OBJECT_NAME => {
			if is_default_fbo {
				0
			} else if let Some(fbo) = state.fbos.get(&fbo_id) {
				match attachment_u32 {
					glow::DEPTH_ATTACHMENT | glow::STENCIL_ATTACHMENT | glow::DEPTH_STENCIL_ATTACHMENT => {
						fbo.depth_stencil_attachment_id.unwrap_or(0) as jint
					}
					a if a >= glow::COLOR_ATTACHMENT0 => fbo.color_attachment_ids.get(&a).copied().unwrap_or(0) as jint,
					_ => 0,
				}
			} else {
				0
			}
		}
		glow::FRAMEBUFFER_ATTACHMENT_DEPTH_SIZE => {
			if is_default_fbo {
				24
			} else if let Some(fbo) = state.fbos.get(&fbo_id) {
				if fbo.depth_stencil_attachment.is_some() { 24 } else { 0 }
			} else {
				0
			}
		}
		glow::FRAMEBUFFER_ATTACHMENT_STENCIL_SIZE => {
			if is_default_fbo {
				8
			} else if let Some(fbo) = state.fbos.get(&fbo_id) {
				if fbo.depth_stencil_attachment.is_some() { 8 } else { 0 }
			} else {
				0
			}
		}
		_ => {
			println!("WARNING: getFramebufferAttachmentParameteri unknown pname: 0x{pname:X}");
			0
		}
	}
}

// @Override public native void uniform1i(int location, int v0);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn uniform1i<'local>(_unowned_env: EnvUnowned<'local>, _this: JObject<'local>, location: jint, v0: jint) {
	let mut state = wgpu();
	let prog_id = state.bound_program;
	if let Some(prog) = state.programs.get_mut(&prog_id) {
		prog.uniform_data.insert(location, v0.to_ne_bytes().to_vec());
	}
}

// @Override public native void uniform1f(int location, float v0);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn uniform1f<'local>(_unowned_env: EnvUnowned<'local>, _this: JObject<'local>, location: jint, v0: jfloat) {
	let mut state = wgpu();
	let prog_id = state.bound_program;
	if let Some(prog) = state.programs.get_mut(&prog_id) {
		prog.uniform_data.insert(location, v0.to_ne_bytes().to_vec());
	}
}

// @Override public native void uniform2f(int location, float v0, float v1);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn uniform2f<'local>(
	_unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	location: jint,
	v0: jfloat,
	v1: jfloat,
) {
	let mut state = wgpu();
	let prog_id = state.bound_program;
	if let Some(prog) = state.programs.get_mut(&prog_id) {
		let mut data = Vec::with_capacity(8);
		data.extend_from_slice(&v0.to_ne_bytes());
		data.extend_from_slice(&v1.to_ne_bytes());
		prog.uniform_data.insert(location, data);
	}
}

// @Override public native void uniform2i(int location, int v0, int v1);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn uniform2i<'local>(_unowned_env: EnvUnowned<'local>, _this: JObject<'local>, location: jint, v0: jint, v1: jint) {
	let mut state = wgpu();
	let prog_id = state.bound_program;
	if let Some(prog) = state.programs.get_mut(&prog_id) {
		let mut data = Vec::with_capacity(8);
		data.extend_from_slice(&v0.to_ne_bytes());
		data.extend_from_slice(&v1.to_ne_bytes());
		prog.uniform_data.insert(location, data);
	}
}

// @Override public native void uniform3f(int location, float v0, float v1, float v2);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn uniform3f<'local>(
	_unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	location: jint,
	v0: jfloat,
	v1: jfloat,
	v2: jfloat,
) {
	let mut state = wgpu();
	let prog_id = state.bound_program;
	if let Some(prog) = state.programs.get_mut(&prog_id) {
		let mut data = Vec::with_capacity(12);
		data.extend_from_slice(&v0.to_ne_bytes());
		data.extend_from_slice(&v1.to_ne_bytes());
		data.extend_from_slice(&v2.to_ne_bytes());
		prog.uniform_data.insert(location, data);
	}
}

// @Override public native void uniform3i(int location, int v0, int v1, int v2);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn uniform3i<'local>(
	_unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	location: jint,
	v0: jint,
	v1: jint,
	v2: jint,
) {
	let mut state = wgpu();
	let prog_id = state.bound_program;
	if let Some(prog) = state.programs.get_mut(&prog_id) {
		let mut data = Vec::with_capacity(12);
		data.extend_from_slice(&v0.to_ne_bytes());
		data.extend_from_slice(&v1.to_ne_bytes());
		data.extend_from_slice(&v2.to_ne_bytes());
		prog.uniform_data.insert(location, data);
	}
}

// @Override public native void uniform4f(int location, float v0, float v1, float v2, float v3);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn uniform4f<'local>(
	_unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	location: jint,
	v0: jfloat,
	v1: jfloat,
	v2: jfloat,
	v3: jfloat,
) {
	let mut state = wgpu();
	let prog_id = state.bound_program;
	if let Some(prog) = state.programs.get_mut(&prog_id) {
		let mut data = Vec::with_capacity(16);
		data.extend_from_slice(&v0.to_ne_bytes());
		data.extend_from_slice(&v1.to_ne_bytes());
		data.extend_from_slice(&v2.to_ne_bytes());
		data.extend_from_slice(&v3.to_ne_bytes());
		prog.uniform_data.insert(location, data);
	}
}

// @Override public native void uniform4i(int location, int v0, int v1, int v2, int v3);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn uniform4i<'local>(
	_unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	location: jint,
	v0: jint,
	v1: jint,
	v2: jint,
	v3: jint,
) {
	let mut state = wgpu();
	let prog_id = state.bound_program;
	if let Some(prog) = state.programs.get_mut(&prog_id) {
		let mut data = Vec::with_capacity(16);
		data.extend_from_slice(&v0.to_ne_bytes());
		data.extend_from_slice(&v1.to_ne_bytes());
		data.extend_from_slice(&v2.to_ne_bytes());
		data.extend_from_slice(&v3.to_ne_bytes());
		prog.uniform_data.insert(location, data);
	}
}

// @Override public native void uniform3(int location, FloatBuffer value);
#[jni_mangle(
	"com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend",
	"uniform3",
	"(ILjava/nio/FloatBuffer;)V"
)]
pub fn uniform3<'local>(
	mut unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	location: jint,
	value: JFloatBuffer<'local>,
) {
	unowned_env
		.with_env(|env| -> jni::errors::Result<()> {
			value.rewind(env)?;
			let mut data = Vec::with_capacity(12);
			for _ in 0..3 {
				data.extend_from_slice(&value.get(env)?.to_ne_bytes());
			}
			let mut state = wgpu();
			let prog_id = state.bound_program;
			if let Some(prog) = state.programs.get_mut(&prog_id) {
				prog.uniform_data.insert(location, data);
			}
			Ok(())
		})
		.resolve::<ThrowRuntimeExAndDefault>();
}

// @Override public native void uniform4(int location, FloatBuffer value);
#[jni_mangle(
	"com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend",
	"uniform4",
	"(ILjava/nio/FloatBuffer;)V"
)]
pub fn uniform4<'local>(
	mut unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	location: jint,
	value: JFloatBuffer<'local>,
) {
	unowned_env
		.with_env(|env| -> jni::errors::Result<()> {
			value.rewind(env)?;
			let mut data = Vec::with_capacity(16);
			for _ in 0..4 {
				data.extend_from_slice(&value.get(env)?.to_ne_bytes());
			}
			let mut state = wgpu();
			let prog_id = state.bound_program;
			if let Some(prog) = state.programs.get_mut(&prog_id) {
				prog.uniform_data.insert(location, data);
			}
			Ok(())
		})
		.resolve::<ThrowRuntimeExAndDefault>();
}

// @Override public native void uniformMatrix3(int location, boolean transpose, FloatBuffer value);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn uniform_matrix3<'local>(
	mut unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	location: jint,
	_transpose: jboolean,
	value: JFloatBuffer<'local>,
) {
	unowned_env
		.with_env(|env| -> jni::errors::Result<()> {
			value.rewind(env)?;
			let mut data = Vec::with_capacity(36);
			for _ in 0..9 {
				data.extend_from_slice(&value.get(env)?.to_ne_bytes());
			}
			let mut state = wgpu();
			let prog_id = state.bound_program;
			if let Some(prog) = state.programs.get_mut(&prog_id) {
				prog.uniform_data.insert(location, data);
			}
			Ok(())
		})
		.resolve::<ThrowRuntimeExAndDefault>();
}

// @Override public native void uniformMatrix4(int location, boolean transpose, FloatBuffer value);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn uniform_matrix4<'local>(
	mut unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	location: jint,
	_transpose: jboolean,
	value: JFloatBuffer<'local>,
) {
	unowned_env
		.with_env(|env| -> jni::errors::Result<()> {
			value.rewind(env)?;
			let mut data = Vec::with_capacity(64);
			for _ in 0..16 {
				data.extend_from_slice(&value.get(env)?.to_ne_bytes());
			}
			let mut state = wgpu();
			let prog_id = state.bound_program;
			if let Some(prog) = state.programs.get_mut(&prog_id) {
				prog.uniform_data.insert(location, data);
			}
			Ok(())
		})
		.resolve::<ThrowRuntimeExAndDefault>();
}

// @Override public native void vertexAttrib2f(int index, float v0, float v1);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn vertex_attrib2f<'local>(
	_unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	index: jint,
	v0: jfloat,
	v1: jfloat,
) {
	let mut state = wgpu();
	if index < state.current_vertex_attribs.len() as _ {
		state.current_vertex_attribs[index as usize] = [v0, v1, 0.0, 1.0];
	}
}

// @Override public native void vertexAttrib3f(int index, float v0, float v1, float v2);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn vertex_attrib3f<'local>(
	_unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	index: jint,
	v0: jfloat,
	v1: jfloat,
	v2: jfloat,
) {
	let mut state = wgpu();
	if index < state.current_vertex_attribs.len() as _ {
		state.current_vertex_attribs[index as usize] = [v0, v1, v2, 1.0];
	}
}

// @Override public native void vertexAttrib4f(int index, float v0, float v1, float v2, float v3);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn vertex_attrib4f<'local>(
	_unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	index: jint,
	v0: jfloat,
	v1: jfloat,
	v2: jfloat,
	v3: jfloat,
) {
	let mut state = wgpu();
	if index < state.current_vertex_attribs.len() as _ {
		state.current_vertex_attribs[index as usize] = [v0, v1, v2, v3];
	}
}

fn gl_target_binding(state: &WgpuState, target: u32) -> u32 {
	match target {
		glow::ARRAY_BUFFER => state.bound_array_buffer,
		glow::ELEMENT_ARRAY_BUFFER => state.bound_element_array_buffer,
		glow::UNIFORM_BUFFER => state.bound_uniform_buffer,
		glow::SHADER_STORAGE_BUFFER => state.bound_shader_storage_buffer,
		glow::COPY_READ_BUFFER => state.bound_copy_read_buffer,
		glow::COPY_WRITE_BUFFER => state.bound_copy_write_buffer,
		glow::PIXEL_PACK_BUFFER => state.bound_pixel_pack_buffer,
		glow::PIXEL_UNPACK_BUFFER => state.bound_pixel_unpack_buffer,
		_ => 0,
	}
}

fn gl_target_set_binding(state: &mut WgpuState, target: u32, buffer: u32) {
	match target {
		glow::ARRAY_BUFFER => state.bound_array_buffer = buffer,
		glow::ELEMENT_ARRAY_BUFFER => state.bound_element_array_buffer = buffer,
		glow::UNIFORM_BUFFER => state.bound_uniform_buffer = buffer,
		glow::SHADER_STORAGE_BUFFER => state.bound_shader_storage_buffer = buffer,
		glow::COPY_READ_BUFFER => state.bound_copy_read_buffer = buffer,
		glow::COPY_WRITE_BUFFER => state.bound_copy_write_buffer = buffer,
		glow::PIXEL_PACK_BUFFER => state.bound_pixel_pack_buffer = buffer,
		glow::PIXEL_UNPACK_BUFFER => state.bound_pixel_unpack_buffer = buffer,
		_ => {}
	}
}

fn gl_usage_to_wgpu(_usage: u32) -> wgpu::BufferUsages {
	wgpu::BufferUsages::COPY_DST
		| wgpu::BufferUsages::COPY_SRC
		| wgpu::BufferUsages::VERTEX
		| wgpu::BufferUsages::INDEX
		| wgpu::BufferUsages::UNIFORM
		| wgpu::BufferUsages::STORAGE
		| wgpu::BufferUsages::INDIRECT
}

/// Upload raw bytes to the buffer bound to `target`, replacing or creating the GPU buffer.
fn buffer_data_raw(state: &mut WgpuState, target: u32, data: &[u8], usage: u32) {
	let buf_id = gl_target_binding(state, target);
	if buf_id == 0 {
		return;
	}
	if let Some(buf_data) = state.buffers.get_mut(&buf_id) {
		buf_data.data = data.to_vec();
		buf_data.usage = gl_usage_to_wgpu(usage);
		buf_data.target = target;
		let device = &state.device;
		let queue = &state.queue;
		buf_data.upload(device, queue);
	}
}

/// Write raw bytes into the buffer bound to `target` at `offset`.
fn buffer_sub_data_raw(state: &mut WgpuState, target: u32, offset: u64, data: &[u8]) {
	let buf_id = gl_target_binding(state, target);
	if buf_id == 0 {
		return;
	}
	if let Some(buf_data) = state.buffers.get_mut(&buf_id) {
		let off = offset as usize;
		let end = off + data.len();
		if end > buf_data.data.len() {
			buf_data.data.resize(end, 0);
		}
		buf_data.data[off..end].copy_from_slice(data);
		if let Some(ref gpu_buf) = buf_data.buffer {
			if (offset + data.len() as u64) <= gpu_buf.size() {
				state.queue.write_buffer(gpu_buf, offset, data);
			} else {
				let device = &state.device;
				let queue = &state.queue;
				buf_data.upload(device, queue);
			}
		}
	}
}

// @Override public native int genBuffers();
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn gen_buffers<'local>(_unowned_env: EnvUnowned<'local>, _this: JObject<'local>) -> jint {
	let mut state = wgpu();
	let id = state.next_buffer_id;
	state.next_buffer_id += 1;
	state.buffers.insert(
		id,
		BufferData {
			buffer: None,
			data: Vec::new(),
			usage: gl_usage_to_wgpu(glow::STATIC_DRAW),
			target: 0,
		},
	);
	id as jint
}

// @Override public native void deleteBuffers(int buffer);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend", "deleteBuffers", "(I)V")]
pub fn delete_buffers_single<'local>(_unowned_env: EnvUnowned<'local>, _this: JObject<'local>, buffer: jint) {
	let mut state = wgpu();
	state.buffers.remove(&(buffer as u32));
}

// @Override public native void deleteBuffers(IntBuffer buffers);
#[jni_mangle(
	"com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend",
	"deleteBuffers",
	"(Ljava/nio/IntBuffer;)V"
)]
pub fn delete_buffers_buffer<'local>(mut unowned_env: EnvUnowned<'local>, _this: JObject<'local>, buffers: JIntBuffer) {
	unowned_env
		.with_env(|env| -> jni::errors::Result<()> {
			let remaining = buffers.remaining(env)?;
			let mut state = wgpu();
			for _ in 0..remaining {
				let id = buffers.get(env)?;
				state.buffers.remove(&(id as u32));
			}
			Ok(())
		})
		.resolve::<ThrowRuntimeExAndDefault>();
}

// @Override public native void bindBuffer(int target, int buffer);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn bind_buffer<'local>(_unowned_env: EnvUnowned<'local>, _this: JObject<'local>, target: jint, buffer: jint) {
	let mut state = wgpu();
	gl_target_set_binding(&mut state, target as u32, buffer as u32);
}

// @Override public native void bindBufferBase(int target, int index, int buffer);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn bind_buffer_base<'local>(
	_unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	target: jint,
	index: jint,
	buffer: jint,
) {
	let mut state = wgpu();
	gl_target_set_binding(&mut state, target as u32, buffer as u32);
	match target as u32 {
		glow::UNIFORM_BUFFER => {
			state.uniform_buffer_bindings.insert(index as u32, buffer as u32);
		}
		glow::SHADER_STORAGE_BUFFER => {
			state.shader_storage_bindings.insert(index as u32, buffer as u32);
		}
		_ => {}
	}
}
// @Override public native void bufferData(int target, long size, int usage);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend", "bufferData", "(IJI)V")]
pub fn buffer_data_size<'local>(
	_unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	target: jint,
	size: jlong,
	usage: jint,
) {
	let mut state = wgpu();
	let data = vec![0u8; size as usize];
	buffer_data_raw(&mut state, target as u32, &data, usage as u32);
}

// @Override public native void bufferData(int target, ByteBuffer data, int usage);
#[jni_mangle(
	"com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend",
	"bufferData",
	"(ILjava/nio/ByteBuffer;I)V"
)]
pub fn buffer_data_byte<'local>(
	mut unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	target: jint,
	data: jni::objects::JByteBuffer<'local>,
	usage: jint,
) {
	unowned_env
		.with_env(|env| -> jni::errors::Result<()> {
			let ptr = env.get_direct_buffer_address(&data)?;
			let cap = env.get_direct_buffer_capacity(&data)?;
			let bytes = unsafe { std::slice::from_raw_parts(ptr, cap) };
			let mut state = wgpu();
			buffer_data_raw(&mut state, target as u32, bytes, usage as u32);
			Ok(())
		})
		.resolve::<ThrowRuntimeExAndDefault>();
}

// @Override public native void bufferData(int target, FloatBuffer data, int usage);
#[jni_mangle(
	"com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend",
	"bufferData",
	"(ILjava/nio/FloatBuffer;I)V"
)]
pub fn buffer_data_float<'local>(
	mut unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	target: jint,
	data: JFloatBuffer<'local>,
	usage: jint,
) {
	unowned_env
		.with_env(|env| -> jni::errors::Result<()> {
			let remaining = data.remaining(env)? as usize;
			let mut floats = Vec::with_capacity(remaining);
			for _ in 0..remaining {
				floats.push(data.get(env)?);
			}
			let bytes = unsafe { std::slice::from_raw_parts(floats.as_ptr() as *const u8, floats.len() * 4) };
			let mut state = wgpu();
			buffer_data_raw(&mut state, target as u32, bytes, usage as u32);
			Ok(())
		})
		.resolve::<ThrowRuntimeExAndDefault>();
}

// @Override public native void bufferData(int target, ShortBuffer data, int usage);
#[jni_mangle(
	"com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend",
	"bufferData",
	"(ILjava/nio/ShortBuffer;I)V"
)]
pub fn buffer_data_short<'local>(
	mut unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	target: jint,
	data: JShortBuffer<'local>,
	usage: jint,
) {
	unowned_env
		.with_env(|env| -> jni::errors::Result<()> {
			let remaining = data.remaining(env)? as usize;
			let mut shorts = Vec::with_capacity(remaining);
			for _ in 0..remaining {
				shorts.push(data.get(env)?);
			}
			let bytes = unsafe { std::slice::from_raw_parts(shorts.as_ptr() as *const u8, shorts.len() * 2) };
			let mut state = wgpu();
			buffer_data_raw(&mut state, target as u32, bytes, usage as u32);
			Ok(())
		})
		.resolve::<ThrowRuntimeExAndDefault>();
}

// @Override public native void bufferData(int target, IntBuffer data, int usage);
#[jni_mangle(
	"com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend",
	"bufferData",
	"(ILjava/nio/IntBuffer;I)V"
)]
pub fn buffer_data_int<'local>(
	mut unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	target: jint,
	data: JIntBuffer<'local>,
	usage: jint,
) {
	unowned_env
		.with_env(|env| -> jni::errors::Result<()> {
			let remaining = data.remaining(env)? as usize;
			let mut ints = Vec::with_capacity(remaining);
			for _ in 0..remaining {
				ints.push(data.get(env)?);
			}
			let bytes = unsafe { std::slice::from_raw_parts(ints.as_ptr() as *const u8, ints.len() * 4) };
			let mut state = wgpu();
			buffer_data_raw(&mut state, target as u32, bytes, usage as u32);
			Ok(())
		})
		.resolve::<ThrowRuntimeExAndDefault>();
}

// @Override public native void bufferData(int target, DoubleBuffer data, int usage);
#[jni_mangle(
	"com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend",
	"bufferData",
	"(ILjava/nio/DoubleBuffer;I)V"
)]
pub fn buffer_data_double<'local>(
	mut unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	target: jint,
	data: JDoubleBuffer<'local>,
	usage: jint,
) {
	unowned_env
		.with_env(|env| -> jni::errors::Result<()> {
			let remaining = data.remaining(env)? as usize;
			let mut doubles = Vec::with_capacity(remaining);
			for _ in 0..remaining {
				doubles.push(data.get(env)?);
			}
			let bytes = unsafe { std::slice::from_raw_parts(doubles.as_ptr() as *const u8, doubles.len() * 8) };
			let mut state = wgpu();
			buffer_data_raw(&mut state, target as u32, bytes, usage as u32);
			Ok(())
		})
		.resolve::<ThrowRuntimeExAndDefault>();
}

// @Override public native void bufferData(int target, int[] data, int usage);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend", "bufferData", "(I[II)V")]
pub fn buffer_data_int_array<'local>(
	mut unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	target: jint,
	data: jni::objects::JIntArray<'local>,
	usage: jint,
) {
	unowned_env
		.with_env(|env| -> jni::errors::Result<()> {
			let elems = unsafe { data.get_elements_critical(env, ReleaseMode::NoCopyBack) }?;
			let bytes = unsafe { std::slice::from_raw_parts(elems.as_ptr() as *const u8, elems.len() * 4) };
			let mut state = wgpu();
			buffer_data_raw(&mut state, target as u32, bytes, usage as u32);
			Ok(())
		})
		.resolve::<ThrowRuntimeExAndDefault>();
}

// @Override public native void bufferData(int target, float[] data, int usage);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend", "bufferData", "(I[FI)V")]
pub fn buffer_data_float_array<'local>(
	mut unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	target: jint,
	data: jni::objects::JFloatArray<'local>,
	usage: jint,
) {
	unowned_env
		.with_env(|env| -> jni::errors::Result<()> {
			let elems = unsafe { data.get_elements_critical(env, ReleaseMode::NoCopyBack) }?;
			let bytes = unsafe { std::slice::from_raw_parts(elems.as_ptr() as *const u8, elems.len() * 4) };
			let mut state = wgpu();
			buffer_data_raw(&mut state, target as u32, bytes, usage as u32);
			Ok(())
		})
		.resolve::<ThrowRuntimeExAndDefault>();
}
// @Override public native void bufferSubData(int target, long offset, ByteBuffer data);
#[jni_mangle(
	"com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend",
	"bufferSubData",
	"(IJLjava/nio/ByteBuffer;)V"
)]
pub fn buffer_sub_data_byte<'local>(
	mut unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	target: jint,
	offset: jlong,
	data: jni::objects::JByteBuffer<'local>,
) {
	unowned_env
		.with_env(|env| -> jni::errors::Result<()> {
			let ptr = env.get_direct_buffer_address(&data)?;
			let cap = env.get_direct_buffer_capacity(&data)?;
			let bytes = unsafe { std::slice::from_raw_parts(ptr, cap) };
			let mut state = wgpu();
			buffer_sub_data_raw(&mut state, target as u32, offset as u64, bytes);
			Ok(())
		})
		.resolve::<ThrowRuntimeExAndDefault>();
}

// @Override public native void bufferSubData(int target, long offset, ShortBuffer data);
#[jni_mangle(
	"com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend",
	"bufferSubData",
	"(IJLjava/nio/ShortBuffer;)V"
)]
pub fn buffer_sub_data_short<'local>(
	mut unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	target: jint,
	offset: jlong,
	data: JShortBuffer<'local>,
) {
	unowned_env
		.with_env(|env| -> jni::errors::Result<()> {
			let remaining = data.remaining(env)? as usize;
			let mut shorts = Vec::with_capacity(remaining);
			for _ in 0..remaining {
				shorts.push(data.get(env)?);
			}
			let bytes = unsafe { std::slice::from_raw_parts(shorts.as_ptr() as *const u8, shorts.len() * 2) };
			let mut state = wgpu();
			buffer_sub_data_raw(&mut state, target as u32, offset as u64, bytes);
			Ok(())
		})
		.resolve::<ThrowRuntimeExAndDefault>();
}

// @Override public native void bufferSubData(int target, long offset, IntBuffer data);
#[jni_mangle(
	"com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend",
	"bufferSubData",
	"(IJLjava/nio/IntBuffer;)V"
)]
pub fn buffer_sub_data_int<'local>(
	mut unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	target: jint,
	offset: jlong,
	data: JIntBuffer<'local>,
) {
	unowned_env
		.with_env(|env| -> jni::errors::Result<()> {
			let remaining = data.remaining(env)? as usize;
			let mut ints = Vec::with_capacity(remaining);
			for _ in 0..remaining {
				ints.push(data.get(env)?);
			}
			let bytes = unsafe { std::slice::from_raw_parts(ints.as_ptr() as *const u8, ints.len() * 4) };
			let mut state = wgpu();
			buffer_sub_data_raw(&mut state, target as u32, offset as u64, bytes);
			Ok(())
		})
		.resolve::<ThrowRuntimeExAndDefault>();
}

// @Override public native void bufferSubData(int target, long offset, FloatBuffer data);
#[jni_mangle(
	"com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend",
	"bufferSubData",
	"(IJLjava/nio/FloatBuffer;)V"
)]
pub fn buffer_sub_data_float<'local>(
	mut unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	target: jint,
	offset: jlong,
	data: JFloatBuffer<'local>,
) {
	unowned_env
		.with_env(|env| -> jni::errors::Result<()> {
			let remaining = data.remaining(env)? as usize;
			let mut floats = Vec::with_capacity(remaining);
			for _ in 0..remaining {
				floats.push(data.get(env)?);
			}
			let bytes = unsafe { std::slice::from_raw_parts(floats.as_ptr() as *const u8, floats.len() * 4) };
			let mut state = wgpu();
			buffer_sub_data_raw(&mut state, target as u32, offset as u64, bytes);
			Ok(())
		})
		.resolve::<ThrowRuntimeExAndDefault>();
}

// @Override public native void bufferSubData(int target, long offset, DoubleBuffer data);
#[jni_mangle(
	"com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend",
	"bufferSubData",
	"(IJLjava/nio/DoubleBuffer;)V"
)]
pub fn buffer_sub_data_double<'local>(
	mut unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	target: jint,
	offset: jlong,
	data: JDoubleBuffer<'local>,
) {
	unowned_env
		.with_env(|env| -> jni::errors::Result<()> {
			let remaining = data.remaining(env)? as usize;
			let mut doubles = Vec::with_capacity(remaining);
			for _ in 0..remaining {
				doubles.push(data.get(env)?);
			}
			let bytes = unsafe { std::slice::from_raw_parts(doubles.as_ptr() as *const u8, doubles.len() * 8) };
			let mut state = wgpu();
			buffer_sub_data_raw(&mut state, target as u32, offset as u64, bytes);
			Ok(())
		})
		.resolve::<ThrowRuntimeExAndDefault>();
}
// @Override public native ByteBuffer mapBuffer(int target, int access);
#[jni_mangle(
	"com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend",
	"mapBuffer",
	"(II)Ljava/nio/ByteBuffer;"
)]
pub fn map_buffer<'local>(
	mut unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	target: jint,
	_access: jint,
) -> jni::objects::JByteBuffer<'local> {
	unowned_env
		.with_env(|env| -> jni::errors::Result<jni::objects::JByteBuffer<'local>> {
			let mut state = wgpu();
			let buf_id = gl_target_binding(&state, target as u32);
			let size = state.buffers.get(&buf_id).map_or(0, |b| b.data.len());
			let staging = vec![0u8; size];
			if let Some(buf_data) = state.buffers.get(&buf_id) {
				let mut staging = buf_data.data.clone();
				let bb = unsafe { env.new_direct_byte_buffer(staging.as_mut_ptr(), staging.len()) }?;
				state.mapped_buffers.insert(target as u32, (buf_id, staging));
				Ok(bb)
			} else {
				let mut staging = staging;
				let bb = unsafe { env.new_direct_byte_buffer(staging.as_mut_ptr(), staging.len()) }?;
				state.mapped_buffers.insert(target as u32, (buf_id, staging));
				Ok(bb)
			}
		})
		.resolve::<ThrowRuntimeExAndDefault>()
}

// @Override public native ByteBuffer mapBuffer(int target, int access, long length, ByteBuffer old_buffer);
#[jni_mangle(
	"com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend",
	"mapBuffer",
	"(IIJLjava/nio/ByteBuffer;)Ljava/nio/ByteBuffer;"
)]
pub fn map_buffer_with_old<'local>(
	mut unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	target: jint,
	_access: jint,
	length: jlong,
	_old_buffer: jni::objects::JByteBuffer<'local>,
) -> jni::objects::JByteBuffer<'local> {
	unowned_env
		.with_env(|env| -> jni::errors::Result<jni::objects::JByteBuffer<'local>> {
			let mut state = wgpu();
			let buf_id = gl_target_binding(&state, target as u32);
			let mut staging = state
				.buffers
				.get(&buf_id)
				.map_or_else(|| vec![0u8; length as usize], |b| b.data.clone());
			staging.resize(length as usize, 0);
			let bb = unsafe { env.new_direct_byte_buffer(staging.as_mut_ptr(), staging.len()) }?;
			state.mapped_buffers.insert(target as u32, (buf_id, staging));
			Ok(bb)
		})
		.resolve::<ThrowRuntimeExAndDefault>()
}

// @Override public native boolean unmapBuffer(int target);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn unmap_buffer<'local>(_unowned_env: EnvUnowned<'local>, _this: JObject<'local>, target: jint) -> jboolean {
	let mut state = wgpu();
	let state: &mut WgpuState = &mut state;
	if let Some((buf_id, staging)) = state.mapped_buffers.remove(&(target as u32)) {
		if let Some(buf_data) = state.buffers.get_mut(&buf_id) {
			buf_data.data = staging;
			let device = &state.device;
			let queue = &state.queue;
			buf_data.upload(device, queue);
		}
	}
	jni::sys::JNI_TRUE as jboolean
}

// @Override public native void bufferStorage(int target, ByteBuffer data, int flags);
#[jni_mangle(
	"com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend",
	"bufferStorage",
	"(ILjava/nio/ByteBuffer;I)V"
)]
pub fn buffer_storage_data<'local>(
	mut unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	target: jint,
	data: jni::objects::JByteBuffer<'local>,
	_flags: jint,
) {
	unowned_env
		.with_env(|env| -> jni::errors::Result<()> {
			let ptr = env.get_direct_buffer_address(&data)?;
			let cap = env.get_direct_buffer_capacity(&data)?;
			let bytes = unsafe { std::slice::from_raw_parts(ptr, cap) };
			let mut state = wgpu();
			buffer_data_raw(&mut state, target as u32, bytes, glow::STATIC_DRAW);
			Ok(())
		})
		.resolve::<ThrowRuntimeExAndDefault>();
}

// @Override public native void bufferStorage(int target, long size, int flags);
#[jni_mangle(
	"com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend",
	"bufferStorage",
	"(IJI)V"
)]
pub fn buffer_storage_size<'local>(
	_unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	target: jint,
	size: jlong,
	_flags: jint,
) {
	let mut state = wgpu();
	let data = vec![0u8; size as usize];
	buffer_data_raw(&mut state, target as u32, &data, glow::STATIC_DRAW);
}

// @Override public native void getBufferSubData(int target, long offset, ByteBuffer data);
#[jni_mangle(
	"com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend",
	"getBufferSubData",
	"(IJLjava/nio/ByteBuffer;)V"
)]
pub fn get_buffer_sub_data_byte<'local>(
	mut unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	target: jint,
	offset: jlong,
	data: jni::objects::JByteBuffer<'local>,
) {
	unowned_env
		.with_env(|env| -> jni::errors::Result<()> {
			let ptr = env.get_direct_buffer_address(&data)?;
			let cap = env.get_direct_buffer_capacity(&data)?;
			let dst = unsafe { std::slice::from_raw_parts_mut(ptr, cap) };
			let state = wgpu();
			let buf_id = gl_target_binding(&state, target as u32);
			if let Some(buf_data) = state.buffers.get(&buf_id) {
				let off = offset as usize;
				let end = std::cmp::min(off + cap, buf_data.data.len());
				if off < end {
					dst[..end - off].copy_from_slice(&buf_data.data[off..end]);
				}
			}
			Ok(())
		})
		.resolve::<ThrowRuntimeExAndDefault>();
}

// @Override public native void getBufferSubData(int target, long offset, ShortBuffer data);
#[jni_mangle(
	"com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend",
	"getBufferSubData",
	"(IJLjava/nio/ShortBuffer;)V"
)]
pub fn get_buffer_sub_data_short<'local>(
	mut unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	target: jint,
	offset: jlong,
	data: JShortBuffer<'local>,
) {
	unowned_env
		.with_env(|env| -> jni::errors::Result<()> {
			let state = wgpu();
			let buf_id = gl_target_binding(&state, target as u32);
			if let Some(buf_data) = state.buffers.get(&buf_id) {
				let off = offset as usize;
				let remaining = data.remaining(env)? as usize;
				for i in 0..remaining {
					let idx = off + i * 2;
					if idx + 1 < buf_data.data.len() {
						let val = i16::from_ne_bytes([buf_data.data[idx], buf_data.data[idx + 1]]);
						data.put(env, val)?;
					}
				}
			}
			Ok(())
		})
		.resolve::<ThrowRuntimeExAndDefault>();
}

// @Override public native void getBufferSubData(int target, long offset, IntBuffer data);
#[jni_mangle(
	"com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend",
	"getBufferSubData",
	"(IJLjava/nio/IntBuffer;)V"
)]
pub fn get_buffer_sub_data_int<'local>(
	mut unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	target: jint,
	offset: jlong,
	data: JIntBuffer<'local>,
) {
	unowned_env
		.with_env(|env| -> jni::errors::Result<()> {
			let state = wgpu();
			let buf_id = gl_target_binding(&state, target as u32);
			if let Some(buf_data) = state.buffers.get(&buf_id) {
				let off = offset as usize;
				let remaining = data.remaining(env)? as usize;
				for i in 0..remaining {
					let idx = off + i * 4;
					if idx + 3 < buf_data.data.len() {
						let val = i32::from_ne_bytes([
							buf_data.data[idx],
							buf_data.data[idx + 1],
							buf_data.data[idx + 2],
							buf_data.data[idx + 3],
						]);
						data.put(env, val)?;
					}
				}
			}
			Ok(())
		})
		.resolve::<ThrowRuntimeExAndDefault>();
}

// @Override public native void getBufferSubData(int target, long offset, FloatBuffer data);
#[jni_mangle(
	"com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend",
	"getBufferSubData",
	"(IJLjava/nio/FloatBuffer;)V"
)]
pub fn get_buffer_sub_data_float<'local>(
	mut unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	target: jint,
	offset: jlong,
	data: JFloatBuffer<'local>,
) {
	unowned_env
		.with_env(|env| -> jni::errors::Result<()> {
			let state = wgpu();
			let buf_id = gl_target_binding(&state, target as u32);
			if let Some(buf_data) = state.buffers.get(&buf_id) {
				let off = offset as usize;
				let remaining = data.remaining(env)? as usize;
				for i in 0..remaining {
					let idx = off + i * 4;
					if idx + 3 < buf_data.data.len() {
						let val = f32::from_ne_bytes([
							buf_data.data[idx],
							buf_data.data[idx + 1],
							buf_data.data[idx + 2],
							buf_data.data[idx + 3],
						]);
						data.put(env, val)?;
					}
				}
			}
			Ok(())
		})
		.resolve::<ThrowRuntimeExAndDefault>();
}

// @Override public native void getBufferSubData(int target, long offset, DoubleBuffer data);
#[jni_mangle(
	"com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend",
	"getBufferSubData",
	"(IJLjava/nio/DoubleBuffer;)V"
)]
pub fn get_buffer_sub_data_double<'local>(
	mut unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	target: jint,
	offset: jlong,
	data: JDoubleBuffer<'local>,
) {
	unowned_env
		.with_env(|env| -> jni::errors::Result<()> {
			let state = wgpu();
			let buf_id = gl_target_binding(&state, target as u32);
			if let Some(buf_data) = state.buffers.get(&buf_id) {
				let off = offset as usize;
				let remaining = data.remaining(env)? as usize;
				for i in 0..remaining {
					let idx = off + i * 8;
					if idx + 7 < buf_data.data.len() {
						let mut b = [0u8; 8];
						b.copy_from_slice(&buf_data.data[idx..idx + 8]);
						data.put(env, f64::from_ne_bytes(b))?;
					}
				}
			}
			Ok(())
		})
		.resolve::<ThrowRuntimeExAndDefault>();
}

// @Override public native int getBufferParameteri(int target, int pname);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn get_buffer_parameteri<'local>(
	_unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	target: jint,
	pname: jint,
) -> jint {
	let state = wgpu();
	let buf_id = gl_target_binding(&state, target as u32);
	if let Some(buf_data) = state.buffers.get(&buf_id) {
		match pname as u32 {
			glow::BUFFER_SIZE => buf_data.data.len() as jint,
			glow::BUFFER_USAGE => glow::STATIC_DRAW as jint,
			glow::BUFFER_MAPPED => {
				if state.mapped_buffers.values().any(|(id, _)| *id == buf_id) {
					glow::TRUE as jint
				} else {
					glow::FALSE as jint
				}
			}
			_ => 0,
		}
	} else {
		0
	}
}

// @Override public native boolean isBuffer(int buffer);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn is_buffer<'local>(_unowned_env: EnvUnowned<'local>, _this: JObject<'local>, buffer: jint) -> jboolean {
	let state = wgpu();
	if state.buffers.contains_key(&(buffer as u32)) {
		jni::sys::JNI_TRUE as jboolean
	} else {
		jni::sys::JNI_FALSE as jboolean
	}
}

// @Override public native ByteBuffer mapBufferRange(int target, long offset, long length, int access);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn map_buffer_range<'local>(
	mut unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	target: jint,
	offset: jlong,
	length: jlong,
	_access: jint,
) -> jni::objects::JByteBuffer<'local> {
	unowned_env
		.with_env(|env| -> jni::errors::Result<jni::objects::JByteBuffer<'local>> {
			let mut state = wgpu();
			let buf_id = gl_target_binding(&state, target as u32);
			let off = offset as usize;
			let len = length as usize;
			let mut staging = if let Some(buf_data) = state.buffers.get(&buf_id) {
				let end = std::cmp::min(off + len, buf_data.data.len());
				if off < end {
					buf_data.data[off..end].to_vec()
				} else {
					vec![0u8; len]
				}
			} else {
				vec![0u8; len]
			};
			staging.resize(len, 0);
			let bb = unsafe { env.new_direct_byte_buffer(staging.as_mut_ptr(), staging.len()) }?;
			state.mapped_buffers.insert(target as u32, (buf_id, staging));
			Ok(bb)
		})
		.resolve::<ThrowRuntimeExAndDefault>()
}

// @Override public native int genVertexArrays();
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn gen_vertex_arrays<'local>(_unowned_env: EnvUnowned<'local>, _this: JObject<'local>) -> jint {
	let mut state = wgpu();
	let id = state.next_vao_id;
	state.next_vao_id += 1;
	state.vaos.insert(id, VertexArrayData::default());
	id as jint
}

// @Override public native void deleteVertexArrays(int array);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn delete_vertex_arrays<'local>(_unowned_env: EnvUnowned<'local>, _this: JObject<'local>, array: jint) {
	let mut state = wgpu();
	let array_u32 = array as u32;
	state.vaos.remove(&array_u32);
	if state.bound_vao == array_u32 {
		state.bound_vao = 0; // Unbind if deleted
	}
}

// @Override public native void bindVertexArray(int array);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn bind_vertex_array<'local>(_unowned_env: EnvUnowned<'local>, _this: JObject<'local>, array: jint) {
	let mut state = wgpu();
	state.bound_vao = array as u32;
}

// @Override public native void vertexAttribPointer(int index, int size, int type, boolean normalized, int stride, long pointer);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn vertex_attrib_pointer<'local>(
	_unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	index: jint,
	size: jint,
	type_: jint,
	normalized: jboolean,
	stride: jint,
	pointer: jlong,
) {
	let mut state = wgpu();
	let state: &mut WgpuState = &mut state;
	let idx = index as usize;
	if let Some(vao) = state.vaos.get_mut(&state.bound_vao) {
		if idx < vao.attribs.len() {
			let a = &mut vao.attribs[idx];
			a.size = size as u32;
			a.type_ = type_ as u32;
			a.normalized = normalized;
			a.integer = false;
			a.stride = stride as u32;
			a.offset = pointer as u64;
			a.binding_index = idx as u32;
			// Legacy vertexAttribPointer implicitly binds the current ARRAY_BUFFER
			vao.bindings[idx].buffer = state.bound_array_buffer;
			vao.bindings[idx].offset = 0;
			vao.bindings[idx].stride = stride as u32;
		}
	}
}

// @Override public native void vertexAttribIPointer(int index, int size, int type, int stride, long pointer);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn vertex_attrib_i_pointer<'local>(
	_unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	index: jint,
	size: jint,
	type_: jint,
	stride: jint,
	pointer: jlong,
) {
	let mut state = wgpu();
	let state: &mut WgpuState = &mut state;
	let idx = index as usize;
	if let Some(vao) = state.vaos.get_mut(&state.bound_vao) {
		if idx < vao.attribs.len() {
			let a = &mut vao.attribs[idx];
			a.size = size as u32;
			a.type_ = type_ as u32;
			a.normalized = false;
			a.integer = true;
			a.stride = stride as u32;
			a.offset = pointer as u64;
			a.binding_index = idx as u32;
			vao.bindings[idx].buffer = state.bound_array_buffer;
			vao.bindings[idx].offset = 0;
			vao.bindings[idx].stride = stride as u32;
		}
	}
}

// @Override public native void enableVertexAttribArray(int index);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn enable_vertex_attrib_array<'local>(_unowned_env: EnvUnowned<'local>, _this: JObject<'local>, index: jint) {
	let mut state = wgpu();
	let state: &mut WgpuState = &mut state;
	if let Some(vao) = state.vaos.get_mut(&state.bound_vao) {
		let idx = index as usize;
		if idx < vao.attribs.len() {
			vao.attribs[idx].enabled = true;
		}
	}
}

// @Override public native void disableVertexAttribArray(int index);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn disable_vertex_attrib_array<'local>(_unowned_env: EnvUnowned<'local>, _this: JObject<'local>, index: jint) {
	let mut state = wgpu();
	let state: &mut WgpuState = &mut state;
	if let Some(vao) = state.vaos.get_mut(&state.bound_vao) {
		let idx = index as usize;
		if idx < vao.attribs.len() {
			vao.attribs[idx].enabled = false;
		}
	}
}

// @Override public native void vertexAttribDivisor(int index, int divisor);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn vertex_attrib_divisor<'local>(
	_unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	index: jint,
	divisor: jint,
) {
	let mut state = wgpu();
	let state: &mut WgpuState = &mut state;
	if let Some(vao) = state.vaos.get_mut(&state.bound_vao) {
		let idx = index as usize;
		if idx < vao.attribs.len() {
			vao.attribs[idx].divisor = divisor as u32;
		}
	}
}

// @Override public native void bindVertexBuffer(int bindingindex, int buffer, long offset, int stride);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn bind_vertex_buffer<'local>(
	_unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	bindingindex: jint,
	buffer: jint,
	offset: jlong,
	stride: jint,
) {
	let mut state = wgpu();
	let state: &mut WgpuState = &mut state;
	if let Some(vao) = state.vaos.get_mut(&state.bound_vao) {
		let idx = bindingindex as usize;
		if idx < vao.bindings.len() {
			vao.bindings[idx].buffer = buffer as u32;
			vao.bindings[idx].offset = offset as u64;
			vao.bindings[idx].stride = stride as u32;
		}
	}
}

// @Override public native void vertexAttribFormat(int attribindex, int size, int type, boolean normalized, int relativeoffset);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn vertex_attrib_format<'local>(
	_unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	attribindex: jint,
	size: jint,
	type_: jint,
	normalized: jboolean,
	relativeoffset: jint,
) {
	let mut state = wgpu();
	let state: &mut WgpuState = &mut state;
	if let Some(vao) = state.vaos.get_mut(&state.bound_vao) {
		let idx = attribindex as usize;
		if idx < vao.attribs.len() {
			let a = &mut vao.attribs[idx];
			a.size = size as u32;
			a.type_ = type_ as u32;
			a.normalized = normalized;
			a.integer = false;
			a.offset = relativeoffset as u64;
		}
	}
}

// @Override public native void vertexAttribIFormat(int attribindex, int size, int type, int relativeoffset);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn vertex_attrib_i_format<'local>(
	_unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	attribindex: jint,
	size: jint,
	type_: jint,
	relativeoffset: jint,
) {
	let mut state = wgpu();
	let state: &mut WgpuState = &mut state;
	if let Some(vao) = state.vaos.get_mut(&state.bound_vao) {
		let idx = attribindex as usize;
		if idx < vao.attribs.len() {
			let a = &mut vao.attribs[idx];
			a.size = size as u32;
			a.type_ = type_ as u32;
			a.normalized = false;
			a.integer = true;
			a.offset = relativeoffset as u64;
		}
	}
}

// @Override public native void vertexAttribBinding(int attribindex, int bindingindex);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn vertex_attrib_binding<'local>(
	_unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	attribindex: jint,
	bindingindex: jint,
) {
	let mut state = wgpu();
	let state: &mut WgpuState = &mut state;
	if let Some(vao) = state.vaos.get_mut(&state.bound_vao) {
		let idx = attribindex as usize;
		if idx < vao.attribs.len() {
			vao.attribs[idx].binding_index = bindingindex as u32;
		}
	}
}

// @Override public native void textureImage2DEXT(int texture, int target, int level, int internalformat, int width, int height, int border, int format, int type, ByteBuffer pixels);
#[allow(private_interfaces)]
#[jni_mangle(
	"com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend",
	"textureImage2DEXT",
	"(IIIIIIIIILjava/nio/ByteBuffer;)V"
)]
pub fn texture_image_2d_ext_byte_buffer<'local>(
	mut unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	texture: jint,
	target: jint,
	level: jint,
	internal_format: jint,
	width: jint,
	height: jint,
	border: jint,
	format: jint,
	type_: jint,
	pixels: JByteBuffer,
) {
	unowned_env
		.with_env(|env| -> jni::errors::Result<()> {
			let p = get_buffer_bytes(env, &pixels.into())?;
			let mut state = wgpu();
			tex_image_2d_inner(
				&mut state,
				texture as u32,
				target as u32,
				level,
				internal_format,
				width,
				height,
				border,
				format as u32,
				type_ as u32,
				p,
			);
			Ok(())
		})
		.resolve::<ThrowRuntimeExAndDefault>();
}

// @Override public native void textureImage2DEXT(int texture, int target, int level, int internalformat, int width, int height, int border, int format, int type, IntBuffer pixels);
#[allow(private_interfaces)]
#[jni_mangle(
	"com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend",
	"textureImage2DEXT",
	"(IIIIIIIIILjava/nio/IntBuffer;)V"
)]
pub fn texture_image_2d_ext_int_buffer<'local>(
	mut unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	texture: jint,
	target: jint,
	level: jint,
	internal_format: jint,
	width: jint,
	height: jint,
	border: jint,
	format: jint,
	type_: jint,
	pixels: JIntBuffer,
) {
	unowned_env
		.with_env(|env| -> jni::errors::Result<()> {
			let p = get_buffer_bytes(env, &pixels.into())?;
			let mut state = wgpu();
			tex_image_2d_inner(
				&mut state,
				texture as u32,
				target as u32,
				level,
				internal_format,
				width,
				height,
				border,
				format as u32,
				type_ as u32,
				p,
			);
			Ok(())
		})
		.resolve::<ThrowRuntimeExAndDefault>();
}

// @Override public native void textureSubImage2D(int texture, int level, int xoffset, int yoffset, int width, int height, int format, int type, ByteBuffer pixels);
#[allow(private_interfaces)]
#[jni_mangle(
	"com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend",
	"textureSubImage2D",
	"(IIIIIIIILjava/nio/ByteBuffer;)V"
)]
pub fn texture_sub_image_2d_byte_buffer<'local>(
	mut unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	texture: jint,
	level: jint,
	xoffset: jint,
	yoffset: jint,
	width: jint,
	height: jint,
	format: jint,
	type_: jint,
	pixels: JByteBuffer,
) {
	unowned_env
		.with_env(|env| -> jni::errors::Result<()> {
			let p = get_buffer_bytes(env, &pixels.into())?;
			let mut state = wgpu();
			tex_sub_image_2d_inner(
				&mut state,
				texture as u32,
				0, // target ignored
				level,
				xoffset,
				yoffset,
				width,
				height,
				format as u32,
				type_ as u32,
				p,
			);
			Ok(())
		})
		.resolve::<ThrowRuntimeExAndDefault>();
}

// @Override public native void textureSubImage2D(int texture, int level, int xoffset, int yoffset, int width, int height, int format, int type, IntBuffer pixels);
#[allow(private_interfaces)]
#[jni_mangle(
	"com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend",
	"textureSubImage2D",
	"(IIIIIIIILjava/nio/IntBuffer;)V"
)]
pub fn texture_sub_image_2d_int_buffer<'local>(
	mut unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	texture: jint,
	level: jint,
	xoffset: jint,
	yoffset: jint,
	width: jint,
	height: jint,
	format: jint,
	type_: jint,
	pixels: JIntBuffer,
) {
	unowned_env
		.with_env(|env| -> jni::errors::Result<()> {
			let p = get_buffer_bytes(env, &pixels.into())?;
			let mut state = wgpu();
			tex_sub_image_2d_inner(
				&mut state,
				texture as u32,
				0, // target ignored
				level,
				xoffset,
				yoffset,
				width,
				height,
				format as u32,
				type_ as u32,
				p,
			);
			Ok(())
		})
		.resolve::<ThrowRuntimeExAndDefault>();
}

// @Override public native int createShader(int type);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn create_shader<'local>(_unowned_env: EnvUnowned<'local>, _this: JObject<'local>, type_: jint) -> jint {
	let mut state = wgpu();
	let id = state.next_shader_id;
	state.next_shader_id += 1;

	let unsupported_stage = |name: &str| {
		println!("Unsupported shader stage type: {name}");
		// Just ignore unsupported ones for now, don't throw...
		// unowned_env
		// 	.with_env(|_env| -> Result<(), jni::errors::Error> {
		// 		Err(jni::errors::Error::NoSuchMethod(format!(
		// 			"Unsupported shader stage type: {name}"
		// 		)))
		// 	})
		// 	.resolve::<ThrowRuntimeExAndDefault>()
	};

	let mut skip_geometry_shader = false;
	let stage = match type_ as u32 {
		glow::VERTEX_SHADER => wgpu::naga::ShaderStage::Vertex,
		glow::FRAGMENT_SHADER => wgpu::naga::ShaderStage::Fragment,
		glow::GEOMETRY_SHADER => {
			unsupported_stage("GEOMETRY_SHADER");
			// return jint::MAX;
			skip_geometry_shader = true;
			wgpu::naga::ShaderStage::Compute
		}
		_ => {
			unsupported_stage(&format!("{type_}"));
			return jint::MAX;
		}
	};

	state.shaders.insert(
		id,
		ShaderData {
			stage,
			source: String::new(),
			orig_source: String::new(),
			module: None,
			compile_status: false,
			info_log: String::new(),
			skip_geometry_shader,
		},
	);
	id as jint
}

// @Override public native void deleteShader(int shader);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn delete_shader<'local>(_unowned_env: EnvUnowned<'local>, _this: JObject<'local>, shader: jint) {
	if shader == jint::MAX {
		return;
	}
	let mut state = wgpu();
	state.shaders.remove(&(shader as u32));
}

// @Override public native void shaderSource(int shader, CharSequence source);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn shader_source<'local>(
	mut unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	shader: jint,
	source: JCharSequence<'local>,
) {
	let source_str = unowned_env
		.with_env(|env| {
			let j_string = source.to_string(env)?;
			let source_rust = j_string.to_string();
			Ok::<String, jni::errors::Error>(source_rust)
		})
		.resolve::<ThrowRuntimeExAndDefault>();
	let mut state = wgpu();
	if let Some(shader_data) = state.shaders.get_mut(&(shader as u32)) {
		let transformed_source = transform_glsl_to_450(&source_str, shader_data.stage);
		println!("Transformed shader({shader}):\n{transformed_source}");
		shader_data.source = transformed_source;
		shader_data.orig_source = source_str;
	}
}

fn transform_glsl_to_450(source: &str, stage: wgpu::naga::ShaderStage) -> String {
	use regex::Regex;

	// Naga's GLSL parser is extremely strict.  It will fail on \r, \0, and BOMs.
	// Try to comprehensively strip these out from the entire string to be safe.
	let mut modified = source.replace(['\u{FEFF}', '\0', '\r'], "");
	modified = modified.trim().to_string();

	// Replace version
	let re_version = Regex::new(r"(?m)^#version\s+\d+(\s+core)?").unwrap();
	modified = re_version.replace_all(&modified, "#version 450").to_string();

	// Alias gl_VertexID and gl_InstanceID
	modified = modified.replace("gl_VertexID", "gl_VertexIndex");
	modified = modified.replace("gl_InstanceID", "gl_InstanceIndex");

	let mut binding_idx = 0;

	// Normal uniform blocks
	let re_block = Regex::new(r"(?m)^(\s*)(layout\([^)]*\)\s*)?uniform\s+([a-zA-Z0-9_]+)\s*\{").unwrap();
	modified = re_block
		.replace_all(&modified, |caps: &regex::Captures| {
			let prefix = &caps[1];
			let existing_layout = caps.get(2).map_or("", |m| m.as_str());
			let name = &caps[3];

			if existing_layout.contains("binding=") {
				format!("{}{}uniform {} {{", prefix, existing_layout, name)
			} else {
				let replacement = format!(
					"{}layout(binding={}) {}uniform {} {{",
					prefix, binding_idx, existing_layout, name
				);
				binding_idx += 1;
				replacement
			}
		})
		.to_string();

	// loose uniforms (samplers and standard types), that aren't supported by modern GLSL.
	let mut samplers_to_rewrite = Vec::new();
	let re_loose_uniform = Regex::new(r"(?m)^(\s*)(layout\([^)]*\)\s*)?uniform\s+([a-zA-Z0-9_]+)\s+([^;]+);").unwrap();

	for caps in re_loose_uniform.captures_iter(&modified.clone()) {
		let type_name = &caps[3];
		let var_name = caps[4].trim();
		if type_name.starts_with("sampler") {
			samplers_to_rewrite.push((type_name.to_string(), var_name.to_string()));
		}
	}

	modified = re_loose_uniform
		.replace_all(&modified, |caps: &regex::Captures| {
			let prefix = &caps[1];
			let existing_layout = caps.get(2).map_or("", |m| m.as_str());
			let type_name = &caps[3];
			let var_list = &caps[4];
			let var_name = var_list.trim();

			let (binding_str, inc) = if existing_layout.contains("binding=") {
				("".to_string(), 0)
			} else {
				(format!("layout(binding={}) ", binding_idx), 1)
			};
			binding_idx += inc;

			if type_name.starts_with("sampler") {
				let tex_type = type_name.replace("sampler", "texture");
				let tex_binding = if existing_layout.contains("binding=") {
					existing_layout.to_string()
				} else {
					format!("layout(binding={}) ", binding_idx - 1)
				};
				let samp_binding = format!("layout(binding={}) ", binding_idx);
				binding_idx += 1; // Extra binding slot for the sampler

				format!(
					"{}{}uniform {} {}_tex;\n{}{}uniform sampler {}_samp;",
					prefix, tex_binding, tex_type, var_name, prefix, samp_binding, var_name
				)
			} else if type_name.starts_with("image") {
				format!("{}{}uniform {} {};", prefix, existing_layout, type_name, var_name)
			} else {
				let first_var = var_list
					.split(|c: char| !c.is_alphanumeric() && c != '_')
					.find(|s| !s.is_empty())
					.unwrap_or("var");
				let block_name = format!("_AutoBlock_{}", first_var);
				format!(
					"{}{}{}uniform {} {{ {} {}; }};",
					prefix, binding_str, existing_layout, block_name, type_name, var_list
				)
			}
		})
		.to_string();

	for (sampler_type, sampler_name) in samplers_to_rewrite {
		let re_tex = Regex::new(&format!(r"\btexture\s*\(\s*{}\s*,", regex::escape(&sampler_name))).unwrap();
		let rep_tex = format!("texture({}({}_tex, {}_samp),", sampler_type, sampler_name, sampler_name);
		modified = re_tex.replace_all(&modified, rep_tex.as_str()).to_string();

		let re_tex_size = Regex::new(&format!(r"\btextureSize\s*\(\s*{}\s*,", regex::escape(&sampler_name))).unwrap();
		let rep_tex_size = format!("textureSize({}_tex,", sampler_name);
		modified = re_tex_size.replace_all(&modified, rep_tex_size.as_str()).to_string();

		let re_texel_fetch = Regex::new(&format!(r"\btexelFetch\s*\(\s*{}\s*,", regex::escape(&sampler_name))).unwrap();
		let rep_texel_fetch = format!("texelFetch({}_tex,", sampler_name);
		modified = re_texel_fetch
			.replace_all(&modified, rep_texel_fetch.as_str())
			.to_string();
	}

	// Auto-assign `layout(location = X)` for `in`/`out` variables that don't have them.
	// To match varyings perfectly between Vertex and Fragment shaders without a global state,
	// collect all varyings, sort them alphabetically, and assign sequential IDs.
	let re_in_out =
		Regex::new(r"(?m)^(\s*)(flat\s+|smooth\s+|centroid\s+)?(in|out)\s+([a-zA-Z0-9_]+)\s+([a-zA-Z0-9_]+)\s*;")
			.unwrap();

	let mut varyings = Vec::new();
	for caps in re_in_out.captures_iter(&modified) {
		let dir = &caps[3];
		let var_name = &caps[5];
		let is_varying = match stage {
			wgpu::naga::ShaderStage::Vertex => dir == "out",
			wgpu::naga::ShaderStage::Fragment => dir == "in",
			_ => false,
		};
		if is_varying {
			varyings.push(var_name.to_string());
		}
	}
	varyings.sort();
	varyings.dedup();

	let mut frag_out_idx = 0;
	let mut attr_in_idx = 99; // Fallback for vertex inputs without layout
	modified = re_in_out
		.replace_all(&modified, |caps: &regex::Captures| {
			let prefix = &caps[1];
			let modifier = caps.get(2).map_or("", |m| m.as_str());
			let dir = &caps[3];
			let type_name = &caps[4];
			let var_name = &caps[5];

			let loc = match stage {
				wgpu::naga::ShaderStage::Vertex => {
					if dir == "out" {
						varyings.iter().position(|r| r == var_name).unwrap() as u32
					} else {
						// Vertex `in` attributes usually have layout(location=X).
						// If they don't, assign a sequential high number just to compile.
						let idx = attr_in_idx;
						attr_in_idx += 1;
						idx
					}
				}
				wgpu::naga::ShaderStage::Fragment => {
					if dir == "in" {
						varyings.iter().position(|r| r == var_name).unwrap() as u32
					} else {
						let idx = frag_out_idx;
						frag_out_idx += 1;
						idx
					}
				}
				_ => 0,
			};

			format!(
				"{}layout(location = {}) {} {} {} {};",
				prefix,
				loc,
				modifier.trim_end(),
				dir,
				type_name,
				var_name
			)
		})
		.to_string();

	modified
}

// @Override public native void compileShader(int shader);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn compile_shader<'local>(_unowned_env: EnvUnowned<'local>, _this: JObject<'local>, shader: jint) {
	let mut state = wgpu();
	if let Some(shader_data) = state.shaders.get_mut(&(shader as u32)) {
		if shader_data.skip_geometry_shader {
			println!("Skipping shader compilation: {shader}");
			return;
		}
		let mut parser = wgpu::naga::front::glsl::Frontend::default();
		let options = wgpu::naga::front::glsl::Options {
			stage: shader_data.stage,
			// TODO: Do we need to set and pass in any defines?
			defines: [].into_iter().collect(),
		};
		match parser.parse(&options, &shader_data.source) {
			Ok(module) => {
				shader_data.module = Some(module);
				shader_data.compile_status = true;
				//shader_data.info_log = "Compiled successfully.".to_string();
			}
			Err(e) => {
				let err_msg = format!("{e:#?}");
				println!(
					"Failed to compile GLSL shader({shader}) {:?}:\n{err_msg}\nSource:\n\"\"\"{}\"\"\"",
					shader_data.stage, shader_data.source
				);
				// for c in shader_data.source.chars() {
				// 	println!("{c}: {}", c as u32);
				// }
				// std::process::exit(42);
				shader_data.module = None;
				shader_data.compile_status = false;
				shader_data.info_log = err_msg;
			}
		}
	}
}

// @Override public native int createProgram();
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn create_program<'local>(_unowned_env: EnvUnowned<'local>, _this: JObject<'local>) -> jint {
	let mut state = wgpu();
	let id = state.next_program_id;
	state.next_program_id += 1;
	state.programs.insert(
		id,
		ProgramData {
			attached_shaders: Vec::new(),
			is_linked: false,
			vs_module: None,
			fs_module: None,
			info_log: String::new(),
			uniform_locations: HashMap::new(),
			next_uniform_location: 0,
			active_uniforms: Vec::new(),
			attrib_locations: HashMap::new(),
			uniform_data: HashMap::new(),
		},
	);
	id as jint
}

// @Override public native void deleteProgram(int program);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn delete_program<'local>(_unowned_env: EnvUnowned<'local>, _this: JObject<'local>, program: jint) {
	let mut state = wgpu();
	state.programs.remove(&(program as u32));
	if state.bound_program == program as u32 {
		state.bound_program = 0;
	}
}

// @Override public native void attachShader(int program, int shader);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn attach_shader<'local>(_unowned_env: EnvUnowned<'local>, _this: JObject<'local>, program: jint, shader: jint) {
	let mut state = wgpu();
	if let Some(prog) = state.programs.get_mut(&(program as u32)) {
		prog.attached_shaders.push(shader as u32);
	}
}

// @Override public native void detachShader(int program, int shader);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn detach_shader<'local>(_unowned_env: EnvUnowned<'local>, _this: JObject<'local>, program: jint, shader: jint) {
	let mut state = wgpu();
	if let Some(prog) = state.programs.get_mut(&(program as u32)) {
		prog.attached_shaders.retain(|&x| x != shader as u32);
	}
}

// @Override public native void linkProgram(int program);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn link_program<'local>(_unowned_env: EnvUnowned<'local>, _this: JObject<'local>, program: jint) {
	let mut state = wgpu();

	let mut vs_module_to_create = None;
	let mut fs_module_to_create = None;
	let mut link_error = String::new();
	let mut found_uniforms = Vec::new();

	if let Some(prog) = state.programs.get(&(program as u32)) {
		for &shader_id in &prog.attached_shaders {
			if let Some(shader_data) = state.shaders.get(&shader_id) {
				if shader_data.skip_geometry_shader {
					println!("Skipping shader {shader_id} on program {program}");
					// Still gotta process the shader to get variables out of it
					use glsl::parser::Parse;
					use glsl::syntax::*;
					let data = match glsl::syntax::ShaderStage::parse(&shader_data.source) {
						Ok(data) => data,
						Err(error) => {
							println!("Error parsing geometry shader: {error:#?}");
							std::process::exit(2);
						}
					};
					for ext_decl in data.0 {
						match ext_decl {
							ExternalDeclaration::Preprocessor(_ignored) => {}
							ExternalDeclaration::Declaration(Declaration::Global(_ignored, _)) => {}
							ExternalDeclaration::Declaration(Declaration::FunctionPrototype(_ignored)) => {}
							ExternalDeclaration::Declaration(Declaration::InitDeclaratorList(_ignored)) => {}
							ExternalDeclaration::Declaration(Declaration::Precision(_prec, _ignored)) => {}
							ExternalDeclaration::Declaration(Declaration::Block(block)) => {
								found_uniforms.push(block.name.0);
							}
							ExternalDeclaration::FunctionDefinition(_ignored) => {}
						}
					}
					// std::process::exit(3);
					continue;
				}
				if !shader_data.compile_status {
					link_error.push_str(&format!("Attached shader {shader_id} is not successfully compiled.\n"));
					continue;
				}
				if let Some(ref module) = shader_data.module {
					println!("{:#?}", &module.global_variables);
					for (idx, var) in module.global_variables.iter() {
						if let Some(name) = &var.name {
							found_uniforms.push(name.clone());
						} else if let Some(range) = module.global_variables.get_span(idx).to_range() {
							let name = &shader_data.source[range];
							found_uniforms.push(name.to_string());
						} else {
							println!(
								"Unfound name in {idx:?} for global variables: {:#?}",
								module.global_variables
							);
						}
					}
					let mut validator = wgpu::naga::valid::Validator::new(
						wgpu::naga::valid::ValidationFlags::all(),
						wgpu::naga::valid::Capabilities::all(),
					);
					if let Err(e) = validator.validate(module) {
						link_error.push_str(&format!("Shader {shader_id} validation error: {e:#?}"));
						println!(
							"Shader {shader_id} validation error: {e:#?}\nSource:\n\"\"\"{}\"\"\"",
							shader_data.source
						);
						std::process::exit(4);
					}

					match shader_data.stage {
						wgpu::naga::ShaderStage::Vertex => {
							vs_module_to_create = Some(module.clone());
						}
						wgpu::naga::ShaderStage::Fragment => {
							fs_module_to_create = Some(module.clone());
						}
						_ => println!(
							"Unhandled/ignored shader stage for program {program}: {:?}",
							shader_data.stage
						),
					}
				}
			}
		}
	}

	let WgpuState { device, programs, .. } = &mut *state;
	if let Some(prog) = programs.get_mut(&(program as u32)) {
		prog.info_log = link_error.clone();

		if !link_error.is_empty() || vs_module_to_create.is_none() || fs_module_to_create.is_none() {
			prog.is_linked = false;
			prog.vs_module = None;
			prog.fs_module = None;
			if link_error.is_empty() {
				prog.info_log = "Missing required vertex or fragment shader attachments.".to_string();
			}
			return;
		}

		let vs_module = vs_module_to_create.map(|m| {
			device.create_shader_module(wgpu::ShaderModuleDescriptor {
				label: Some(&format!("Program {} VS", program)),
				source: wgpu::ShaderSource::Naga(std::borrow::Cow::Owned(m)),
			})
		});
		let fs_module = fs_module_to_create.map(|m| {
			device.create_shader_module(wgpu::ShaderModuleDescriptor {
				label: Some(&format!("Program {} FS", program)),
				source: wgpu::ShaderSource::Naga(std::borrow::Cow::Owned(m)),
			})
		});

		prog.vs_module = vs_module;
		prog.fs_module = fs_module;
		prog.is_linked = true;
		prog.info_log.push_str("Linked successfully.\n");

		prog.uniform_locations.clear();
		prog.active_uniforms.clear();
		prog.next_uniform_location = 0;
		for name in found_uniforms {
			let actual_name = if name.starts_with("_AutoBlock_") {
				&name["_AutoBlock_".len()..]
			} else {
				&name
			};
			if !prog.uniform_locations.contains_key(actual_name) {
				prog.uniform_locations
					.insert(actual_name.to_string(), prog.next_uniform_location);
				// size = 1, type = glow::FLOAT (dummy type, GLSM mostly uses this to count/discover them)
				prog.active_uniforms.push((actual_name.to_string(), 1, glow::FLOAT));
				prog.next_uniform_location += 1;
			}
		}
	}
}

// @Override public native void useProgram(int program);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn use_program<'local>(_unowned_env: EnvUnowned<'local>, _this: JObject<'local>, program: jint) {
	let mut state = wgpu();
	state.bound_program = program as u32;
}

// @Override public native String getShaderInfoLog(int shader, int maxLength);
#[jni_mangle(
	"com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend",
	"getShaderInfoLog",
	"(II)Ljava/lang/String;"
)]
pub fn get_shader_info_log_string<'local>(
	mut unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	shader: jint,
	_max_length: jint,
) -> jstring {
	let log = wgpu()
		.shaders
		.get(&(shader as u32))
		.map(|s| s.info_log.clone())
		.unwrap_or_default();
	unowned_env
		.with_env(|env| env.new_string(log))
		.resolve::<ThrowRuntimeExAndDefault>()
		.into_raw()
}

// @Override public native void getShaderInfoLog(int shader, IntBuffer length, ByteBuffer infoLog);
#[jni_mangle(
	"com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend",
	"getShaderInfoLog",
	"(ILjava/nio/IntBuffer;Ljava/nio/ByteBuffer;)V"
)]
pub fn get_shader_info_log_buffer<'local>(
	mut unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	shader: jint,
	length: JIntBuffer,
	info_log: JByteBuffer,
) {
	let log = wgpu()
		.shaders
		.get(&(shader as u32))
		.map(|s| s.info_log.clone())
		.unwrap_or_default();
	unowned_env
		.with_env(|env| {
			let bytes = log.as_bytes();
			for &b in bytes {
				info_log.put(env, b as jbyte)?;
			}
			length.put(env, bytes.len() as jint)?;
			Ok::<(), jni::errors::Error>(())
		})
		.resolve::<ThrowRuntimeExAndDefault>();
}

// @Override public native String getProgramInfoLog(int program, int maxLength);
#[jni_mangle(
	"com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend",
	"getProgramInfoLog",
	"(II)Ljava/lang/String;"
)]
pub fn get_program_info_log_string<'local>(
	mut unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	program: jint,
	_max_length: jint,
) -> jstring {
	let log = wgpu()
		.programs
		.get(&(program as u32))
		.map(|p| p.info_log.clone())
		.unwrap_or_default();
	unowned_env
		.with_env(|env| env.new_string(log))
		.resolve::<ThrowRuntimeExAndDefault>()
		.into_raw()
}

// @Override public native void getProgramInfoLog(int program, IntBuffer length, ByteBuffer infoLog);
#[jni_mangle(
	"com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend",
	"getProgramInfoLog",
	"(ILjava/nio/IntBuffer;Ljava/nio/ByteBuffer;)V"
)]
pub fn get_program_info_log_buffer<'local>(
	mut unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	program: jint,
	length: JIntBuffer,
	info_log: JByteBuffer,
) {
	let log = wgpu()
		.programs
		.get(&(program as u32))
		.map(|p| p.info_log.clone())
		.unwrap_or_default();
	unowned_env
		.with_env(|env| {
			let bytes = log.as_bytes();
			for &b in bytes {
				info_log.put(env, b as jbyte)?;
			}
			length.put(env, bytes.len() as jint)?;
			Ok::<(), jni::errors::Error>(())
		})
		.resolve::<ThrowRuntimeExAndDefault>();
}

// @Override public native int getShaderi(int shader, int pname);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn get_shaderi<'local>(
	_unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	shader: jint,
	pname: jint,
) -> jint {
	let state = wgpu();
	if let Some(shader_data) = state.shaders.get(&(shader as u32)) {
		match pname as u32 {
			glow::SHADER_TYPE => match shader_data.stage {
				wgpu::naga::ShaderStage::Vertex => glow::VERTEX_SHADER as jint,
				wgpu::naga::ShaderStage::Fragment => glow::FRAGMENT_SHADER as jint,
				_ => glow::VERTEX_SHADER as jint,
			},
			glow::COMPILE_STATUS => {
				if shader_data.compile_status || shader_data.skip_geometry_shader {
					glow::TRUE as jint
				} else {
					glow::FALSE as jint
				}
			}
			glow::INFO_LOG_LENGTH => shader_data.info_log.len() as jint,
			_ => 0,
		}
	} else {
		0
	}
}

// @Override public native int getProgrami(int program, int pname);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn get_programi<'local>(
	_unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	program: jint,
	pname: jint,
) -> jint {
	let state = wgpu();
	if let Some(prog) = state.programs.get(&(program as u32)) {
		match pname as u32 {
			glow::LINK_STATUS => {
				if prog.is_linked {
					glow::TRUE as jint
				} else {
					glow::FALSE as jint
				}
			}
			glow::ATTACHED_SHADERS => prog.attached_shaders.len() as jint,
			glow::INFO_LOG_LENGTH => prog.info_log.len() as jint,
			glow::ACTIVE_ATTRIBUTES => prog.attrib_locations.len() as jint,
			glow::ACTIVE_UNIFORMS => prog.active_uniforms.len() as jint,
			glow::ACTIVE_UNIFORM_MAX_LENGTH => {
				prog.active_uniforms
					.iter()
					.map(|(name, _, _)| name.len())
					.max()
					.unwrap_or(0) as jint
					+ 1
			}
			glow::ACTIVE_ATTRIBUTE_MAX_LENGTH => {
				prog.attrib_locations.keys().map(|name| name.len()).max().unwrap_or(0) as jint + 1
			}
			_ => 0,
		}
	} else {
		0
	}
}

// @Override public native void getProgramiv(int program, int pname, IntBuffer params);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn get_programiv<'local>(
	mut unowned_env: EnvUnowned<'local>,
	this: JObject<'local>,
	program: jint,
	pname: jint,
	params: JIntBuffer,
) {
	let result = get_programi(
		unsafe { EnvUnowned::from_raw(unowned_env.as_raw()) },
		this,
		program,
		pname,
	);
	unowned_env
		.with_env(|env| {
			params.put(env, result)?;
			Ok::<(), jni::errors::Error>(())
		})
		.resolve::<ThrowRuntimeExAndDefault>();
}

// @Override public native String getActiveUniform(int program, int index, int maxLength, IntBuffer sizeType);
#[jni_mangle(
	"com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend",
	"getActiveUniform",
	"(IIILjava/nio/IntBuffer;)Ljava/lang/String;"
)]
pub fn get_active_uniform_string<'local>(
	mut unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	program: jint,
	index: jint,
	_max_length: jint,
	size_type: JIntBuffer,
) -> jstring {
	unowned_env
		.with_env(|env| -> jni::errors::Result<jstring> {
			let mut name = String::new();
			let mut size = 0;
			let mut typ = 0;

			let state = wgpu();
			if let Some(prog) = state.programs.get(&(program as u32))
				&& let Some(uniform) = prog.active_uniforms.get(index as usize)
			{
				name = uniform.0.clone();
				size = uniform.1;
				typ = uniform.2;
			}

			if !size_type.is_null() {
				let remaining = size_type.remaining(env)?;
				if remaining >= 1 {
					size_type.put(env, size as jint)?;
				}
				if remaining >= 2 {
					size_type.put(env, typ as jint)?;
				}
			}

			Ok(env.new_string(name)?.into_raw())
		})
		.resolve::<ThrowRuntimeExAndDefault>()
}

// @Override public native void getActiveUniform(int program, int index, IntBuffer length, IntBuffer size, IntBuffer type, ByteBuffer name);
#[jni_mangle(
	"com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend",
	"getActiveUniform",
	"(IILjava/nio/IntBuffer;Ljava/nio/IntBuffer;Ljava/nio/IntBuffer;Ljava/nio/ByteBuffer;)V"
)]
pub fn get_active_uniform_buffer<'local>(
	mut unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	program: jint,
	index: jint,
	length: JIntBuffer,
	size_buf: JIntBuffer,
	type_buf: JIntBuffer,
	name_buf: jni::objects::JByteBuffer<'local>,
) {
	unowned_env
		.with_env(|env| -> jni::errors::Result<()> {
			let mut name = String::new();
			let mut size = 0;
			let mut typ = 0;

			let state = wgpu();
			if let Some(prog) = state.programs.get(&(program as u32)) {
				if let Some(uniform) = prog.active_uniforms.get(index as usize) {
					name = uniform.0.clone();
					size = uniform.1;
					typ = uniform.2;
				}
			}

			if !length.is_null() && length.remaining(env)? >= 1 {
				length.put(env, name.len() as jint)?;
			}
			if !size_buf.is_null() && size_buf.remaining(env)? >= 1 {
				size_buf.put(env, size as jint)?;
			}
			if !type_buf.is_null() && type_buf.remaining(env)? >= 1 {
				type_buf.put(env, typ as jint)?;
			}

			if !name_buf.is_null() {
				let name_bytes = name.as_bytes();
				let direct_buf_ptr = env.get_direct_buffer_address(&name_buf)?;
				let direct_buf_cap = env.get_direct_buffer_capacity(&name_buf)?;
				let direct_buf = unsafe { std::slice::from_raw_parts_mut(direct_buf_ptr, direct_buf_cap) };

				let len = std::cmp::min(name_bytes.len(), direct_buf.len());
				direct_buf[..len].copy_from_slice(&name_bytes[..len]);
				if len < direct_buf.len() {
					direct_buf[len] = 0; // null terminator
				}
			}

			Ok(())
		})
		.resolve::<ThrowRuntimeExAndDefault>();
}

// @Override public native void bindAttribLocation(int program, int index, CharSequence name);
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn bind_attrib_location<'local>(
	mut unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	program: jint,
	index: jint,
	name: JCharSequence<'local>,
) {
	unowned_env
		.with_env(|env| -> jni::errors::Result<()> {
			let j_string = name.to_string(env)?;
			let name_str = j_string.to_string();

			let mut state = wgpu();
			if let Some(prog) = state.programs.get_mut(&(program as u32)) {
				prog.attrib_locations.insert(name_str, index);
			}
			Ok(())
		})
		.resolve::<ThrowRuntimeExAndDefault>();
}

// @Override public native int getAttribLocation(int program, CharSequence name);
#[jni_mangle(
	"com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend",
	"getAttribLocation",
	"(ILjava/lang/CharSequence;)I"
)]
pub fn get_attrib_location_char_sequence<'local>(
	mut unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	program: jint,
	name: JCharSequence<'local>,
) -> jint {
	unowned_env
		.with_env(|env| -> jni::errors::Result<jint> {
			let j_string = name.to_string(env)?;
			let name_str = j_string.to_string();
			let state = wgpu();
			if let Some(prog) = state.programs.get(&(program as u32)) {
				if let Some(&loc) = prog.attrib_locations.get(&name_str) {
					return Ok(loc);
				}
			}
			Ok(-1)
		})
		.resolve::<ThrowRuntimeExAndDefault>()
}

// @Override public native int getAttribLocation(int program, ByteBuffer name);
#[jni_mangle(
	"com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend",
	"getAttribLocation",
	"(ILjava/nio/ByteBuffer;)I"
)]
pub fn get_attrib_location_buffer<'local>(
	mut unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	program: jint,
	name: JByteBuffer<'local>,
) -> jint {
	unowned_env
		.with_env(|env| -> jni::errors::Result<jint> {
			let buf = name.array(env)?;
			let elems = unsafe { buf.get_elements_critical(env, ReleaseMode::NoCopyBack) }?;
			let len = elems.len();
			let len = elems[0..len]
				.iter()
				.enumerate()
				.find_map(|(i, &c)| if c == 0 { Some(i) } else { None })
				.unwrap_or(len);
			let i8_slice: &[i8] = &elems[..len];
			let u8_slice: &[u8] = unsafe { std::slice::from_raw_parts(i8_slice.as_ptr() as *const u8, i8_slice.len()) };
			let name_str = std::str::from_utf8(u8_slice).unwrap_or("").to_string();
			let state = wgpu();
			if let Some(prog) = state.programs.get(&(program as u32)) {
				if let Some(&loc) = prog.attrib_locations.get(&name_str) {
					return Ok(loc);
				}
			}
			Ok(-1)
		})
		.resolve::<ThrowRuntimeExAndDefault>()
}

// @Override public native int getUniformLocation(int program, CharSequence name);
#[jni_mangle(
	"com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend",
	"getUniformLocation",
	"(ILjava/lang/CharSequence;)I"
)]
pub fn get_uniform_location_char_sequence<'local>(
	mut unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	program: jint,
	name: JCharSequence<'local>,
) -> jint {
	unowned_env
		.with_env(|env| -> jni::errors::Result<jint> {
			let j_string = name.to_string(env)?;
			let name_str = j_string.to_string();
			let mut state = wgpu();
			if let Some(prog) = state.programs.get_mut(&(program as u32)) {
				if let Some(&loc) = prog.uniform_locations.get(&name_str) {
					return Ok(loc);
				}
				println!(
					"Shader Uniform name not found '{name_str}' out of: {:?}",
					prog.uniform_locations
				);
			}
			Ok(-1)
		})
		.resolve::<ThrowRuntimeExAndDefault>()
}

// @Override public native int getUniformLocation(int program, ByteBuffer name);
#[jni_mangle(
	"com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend",
	"getUniformLocation",
	"(ILjava/nio/ByteBuffer;)I"
)]
pub fn get_uniform_location_buffer<'local>(
	mut unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	program: jint,
	name: JByteBuffer,
) -> jint {
	unowned_env
		.with_env(|env| -> jni::errors::Result<jint> {
			let buf = name.array(env)?;
			let elems = unsafe { buf.get_elements_critical(env, ReleaseMode::NoCopyBack) }?;
			let len = elems.len();
			let len = elems[0..len]
				.iter()
				.enumerate()
				.find_map(|(i, &c)| if c == 0 { Some(i) } else { None })
				.unwrap_or(len);
			let i8_slice: &[i8] = &elems[..len];
			// java sucks...
			let u8_slice: &[u8] = unsafe { std::slice::from_raw_parts(i8_slice.as_ptr() as *const u8, i8_slice.len()) };
			let name_str = std::str::from_utf8(u8_slice).unwrap_or("").to_string();

			let mut state = wgpu();
			if let Some(prog) = state.programs.get_mut(&(program as u32)) {
				if let Some(&loc) = prog.uniform_locations.get(&name_str) {
					return Ok(loc);
				}
			}
			Ok(-1)
		})
		.resolve::<ThrowRuntimeExAndDefault>()
}

#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn get_integer<'local>(mut unowned_env: EnvUnowned<'local>, _this: JObject<'local>, pname: jint) -> jint {
	println!("getInteger(0x{pname:X})");

	// Safely init/grab wgpu limits before any matches, as this is often called very early
	let limits = unowned_env
		.with_env(|env| Ok::<wgpu::Limits, jni::errors::Error>(wgpu_init(env).adapter_limits.clone()))
		.resolve::<ThrowRuntimeExAndDefault>();

	match pname as u32 {
		glow::MAX_TEXTURE_IMAGE_UNITS => {
			let _real_limit = limits.max_sampled_textures_per_shader_stage as jint;
			32 // fake_limit_to_make_glsm_not_crash
		}
		glow::MAX_IMAGE_UNITS => limits.max_storage_textures_per_shader_stage as jint,
		glow::MAX_SHADER_STORAGE_BUFFER_BINDINGS => limits.max_storage_buffers_per_shader_stage as jint,
		glow::MAX_COMBINED_TEXTURE_IMAGE_UNITS => limits.max_sampled_textures_per_shader_stage as jint,
		glow::MAX_TEXTURE_SIZE => limits.max_texture_dimension_2d as jint,
		glow::MAX_3D_TEXTURE_SIZE => limits.max_texture_dimension_3d as jint,
		glow::MAX_CUBE_MAP_TEXTURE_SIZE => limits.max_texture_dimension_2d as jint,
		glow::MAX_ARRAY_TEXTURE_LAYERS => limits.max_texture_array_layers as jint,
		glow::MAX_RENDERBUFFER_SIZE => limits.max_texture_dimension_2d as jint,
		glow::MAX_COLOR_ATTACHMENTS => 8,
		glow::MAX_DRAW_BUFFERS => 8,
		glow::MAX_VERTEX_ATTRIBS => limits.max_vertex_attributes as jint,
		glow::MAX_UNIFORM_BUFFER_BINDINGS => limits.max_uniform_buffers_per_shader_stage as jint,
		glow::MAX_UNIFORM_BLOCK_SIZE => limits.max_uniform_buffer_binding_size as jint,
		glow::UNIFORM_BUFFER_OFFSET_ALIGNMENT => limits.min_uniform_buffer_offset_alignment as jint,
		glow::MAX_VERTEX_UNIFORM_VECTORS => (limits.max_uniform_buffer_binding_size / 16) as jint,
		glow::MAX_FRAGMENT_UNIFORM_VECTORS => (limits.max_uniform_buffer_binding_size / 16) as jint,
		glow::MAX_VARYING_VECTORS => (limits.max_inter_stage_shader_variables / 4) as jint,
		glow::CONTEXT_PROFILE_MASK => GL_CONTEXT_CORE_PROFILE_BIT as jint,
		glow::DRAW_BUFFER => {
			if wgpu().bound_draw_fbo == 0 {
				glow::BACK as jint
			} else {
				glow::COLOR_ATTACHMENT0 as jint
			}
		}
		glow::READ_BUFFER => {
			if wgpu().bound_read_fbo == 0 {
				glow::BACK as jint
			} else {
				glow::COLOR_ATTACHMENT0 as jint
			}
		}
		glow::TEXTURE_BINDING_2D => {
			let state = wgpu();
			state.bound_textures[state.active_texture_unit as usize] as jint
		}
		glow::TEXTURE_BINDING_1D
		| glow::TEXTURE_BINDING_3D
		| glow::TEXTURE_BINDING_CUBE_MAP
		| glow::TEXTURE_BINDING_2D_ARRAY
		| glow::TEXTURE_BINDING_2D_MULTISAMPLE => 0,
		glow::ACTIVE_TEXTURE => (wgpu().active_texture_unit + glow::TEXTURE0) as jint,
		glow::CURRENT_PROGRAM => wgpu().bound_program as jint,
		glow::VERTEX_ARRAY_BINDING => wgpu().bound_vao as jint,
		glow::READ_FRAMEBUFFER_BINDING => wgpu().bound_read_fbo as jint,
		glow::DRAW_FRAMEBUFFER_BINDING /*| glow::FRAMEBUFFER_BINDING*/ => wgpu().bound_draw_fbo as jint,
		_ => todo!("getInteger(0x{pname:X})"),
	}
}

#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn get_float<'local>(_unowned_env: EnvUnowned<'local>, _this: JObject<'local>, pname: jint) -> jfloat {
	println!("getFloat(0x{pname:X})");
	match pname as u32 {
		// Just report 16.0 as the max, if it's requested but the device doesn't support it then it
		// will just use the highest that it does support anyway, and 16.0 is the general max on
		// anything resembling modern hardware, or even older, anyway, and is webGPU default.
		glow::MAX_TEXTURE_MAX_ANISOTROPY => 16.0,
		glow::LINE_WIDTH => 1.0,
		glow::POINT_SIZE => 1.0,
		glow::POINT_FADE_THRESHOLD_SIZE => 1.0,
		_ => todo!("getFloat(0x{pname:X})"),
	}
}

#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn get_floatv<'local>(mut unowned_env: EnvUnowned<'local>, this: JObject<'local>, pname: jint, out: JFloatBuffer) {
	println!("getFloatv(0x{pname:X})");

	match pname as u32 {
		glow::ALIASED_POINT_SIZE_RANGE
		| glow::SMOOTH_POINT_SIZE_RANGE
		| glow::ALIASED_LINE_WIDTH_RANGE
		| glow::SMOOTH_LINE_WIDTH_RANGE => {
			unowned_env
				.with_env(|env| {
					out.put(env, 1.0)?.put(env, 1.0)?;
					Ok::<(), jni::errors::Error>(())
				})
				.resolve::<ThrowRuntimeExAndDefault>();
		}
		_ => {
			let result = get_float(unsafe { EnvUnowned::from_raw(unowned_env.as_raw()) }, this, pname);
			unowned_env
				.with_env(|env| {
					out.put(env, result)?;
					Ok::<(), jni::errors::Error>(())
				})
				.resolve::<ThrowRuntimeExAndDefault>();
		}
	}
}

#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn get_string<'local>(mut unowned_env: EnvUnowned<'local>, _this: JObject<'local>, pname: jint) -> jstring {
	unowned_env
		.with_env(|env| {
			let wgpu = wgpu_init(env);
			match pname as u32 {
				glow::VENDOR => env.new_string(format!(
					"{} ({})",
					&wgpu.adapter_info.driver, &wgpu.adapter_info.backend,
				)),
				glow::RENDERER => env.new_string(&wgpu.adapter_info.name),
				glow::VERSION => env.new_string(&wgpu.adapter_info.driver_info),
				glow::SHADING_LANGUAGE_VERSION => env.new_string("4.5.0"),
				glow::EXTENSIONS => env.new_string("GL_ARB_direct_state_access GL_EXT_texture_filter_anisotropic GL_ARB_compute_shader GL_ARB_shader_storage_buffer_object"),
				_ => todo!("getString(0x{pname:X})"),
			}
		})
		.resolve::<ThrowRuntimeExAndDefault>()
		.as_raw()
}

// @Override public native int getError();
#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn get_error<'local>(_unowned_env: EnvUnowned<'local>, _this: JObject<'local>) -> jint {
	let mut state = wgpu();
	let err = state.gl_error;
	state.gl_error = glow::NO_ERROR;
	err as jint
}

#[cfg(test)]
mod tests {
	use crate::transform_glsl_to_450;

	const GLSL_VERT_SELECTION_BOX: &str = r"#version 330 core

uniform mat4 u_MVP;
uniform vec3 u_Min;
uniform vec3 u_Max;

const vec3 edges[24] = vec3[24](
    vec3(0,0,0), vec3(1,0,0),  vec3(1,0,0), vec3(1,0,1),
    vec3(1,0,1), vec3(0,0,1),  vec3(0,0,1), vec3(0,0,0),
    vec3(0,1,0), vec3(1,1,0),  vec3(1,1,0), vec3(1,1,1),
    vec3(1,1,1), vec3(0,1,1),  vec3(0,1,1), vec3(0,1,0),
    vec3(0,0,0), vec3(0,1,0),  vec3(1,0,0), vec3(1,1,0),
    vec3(1,0,1), vec3(1,1,1),  vec3(0,0,1), vec3(0,1,1)
);

void main() {
    vec3 pos = mix(u_Min, u_Max, edges[gl_VertexID]);
    gl_Position = u_MVP * vec4(pos, 1.0);
}
";

	const GLSL_VERT_FONT_FILTER: &str = r"#version 330 core

layout(location = 0) in vec2 a_Position;
layout(location = 1) in vec2 a_TexCoord0;
layout(location = 2) in vec4 a_Color;
layout(location = 3) in vec4 a_TexBounds;

uniform mat4 u_MVPMatrix;

out vec4 tB;
out vec4 color;
out vec2 texCoord;

void main() {
    gl_Position = u_MVPMatrix * vec4(a_Position, 0.0, 1.0);
    texCoord = a_TexCoord0;
    color = a_Color;
    tB = a_TexBounds;
}
";

	#[test]
	fn shader_330_core_vert() {
		let stage = wgpu::naga::ShaderStage::Vertex;
		let mut parser = wgpu::naga::front::glsl::Frontend::default();
		let options = wgpu::naga::front::glsl::Options {
			stage,
			defines: [].into_iter().collect(),
		};
		let transformed_source = transform_glsl_to_450(GLSL_VERT_FONT_FILTER, stage);
		match parser.parse(&options, &transformed_source) {
			Ok(_module) => {}
			Err(e) => {
				let err_msg = format!("{e:#?}");
				panic!(
					"Failed to compile GLSL shader:\n{err_msg}\nSource:\n{}",
					&transformed_source
				);
			}
		}
	}
}
