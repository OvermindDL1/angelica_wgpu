#![allow(non_snake_case)]
//! This is implementing Minecraft's Angelia's GLSM RenderBackend for WGPU.
//! Think of this like zink, but from a slightly different GL State Manager to on top of WGPU.

use jni::errors::ThrowRuntimeExAndDefault;
use jni::objects::JObject;
use jni::sys::{jboolean, jfloat, jint, jstring};
use jni::{bind_java_type, jni_mangle, Env, EnvUnowned};
use pollster::FutureExt as _;
use raw_window_handle::{RawDisplayHandle, RawWindowHandle};
use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::sync::{Mutex, MutexGuard, OnceLock};

const GL_CONTEXT_CORE_PROFILE_BIT: u32 = 0x00000001;

bind_java_type! {
	rust_type = LwjglDisplay,
	java_type = org.lwjglx.opengl.Display,

	methods {
		static fn get_window() -> jlong,
	},
}

bind_java_type! {
	rust_type = SDLProperties,
	java_type = org.lwjgl.sdl.SDLProperties,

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
/// WGPU doesn't have FBOs directly, so we map them to a collection of TextureViews.
#[derive(Debug)]
pub struct FramebufferData {
	pub color_attachments: Vec<wgpu::TextureView>,
	pub depth_stencil_attachment: Option<wgpu::TextureView>,
	// Add other relevant FBO state like dimensions, etc.
	pub width: u32,
	pub height: u32,
}

/// Placeholder for a key that uniquely identifies a WGPU RenderPipeline.
/// This will eventually contain all the OpenGL state that influences pipeline creation.
#[derive(Debug, PartialEq, Eq, Hash)]
pub struct PipelineStateKey {
	// TODO: Add fields for shader program, vertex format, blend state, depth/stencil state, etc.
	pub program_id: u32,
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
	pub buffers: HashMap<u32, wgpu::Buffer>,
	pub textures: HashMap<u32, wgpu::Texture>, // Stores the base texture, views will be created as needed
	pub fbos: HashMap<u32, FramebufferData>,
	// TODO: Add samplers, shaders, programs, vertex arrays, etc.

	// OpenGL State Tracking
	pub bound_fbo: u32, // 0 for default framebuffer
	pub bound_program: u32,
	pub bound_vao: u32,
	pub active_texture_unit: u32,
	pub bound_textures: [u32; 32], // Max texture units, stores GL texture ID
	// TODO: Add more state: blend_enabled, depth_test_enabled, blend_func, depth_func, viewport, scissor, etc.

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

		let mut state = WgpuState {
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
			textures: HashMap::new(),
			fbos: HashMap::new(),

			bound_fbo: 0, // Default framebuffer
			bound_program: 0,
			bound_vao: 0,
			active_texture_unit: 0,
			bound_textures: [0; 32], // All texture units initially unbound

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

#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn stencil_func<'local>(
	mut unowned_env: EnvUnowned<'local>,
	_this: JObject<'local>,
	func: jint,
	ref_: jint,
	mask: jint,
) {
}

#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn get_integer<'local>(mut unowned_env: EnvUnowned<'local>, _this: JObject<'local>, pname: jint) -> jint {
	dbg!(pname);
	match pname as u32 {
		glow::MAX_TEXTURE_IMAGE_UNITS => unowned_env
			.with_env(|env| {
				Ok::<jint, jni::errors::Error>(
					// This is the first thing MC calls, so we gotta init it here...
					wgpu_init(env).adapter_limits.max_sampled_textures_per_shader_stage as jint,
				)
			})
			.resolve::<ThrowRuntimeExAndDefault>(),
		glow::MAX_IMAGE_UNITS => wgpu().adapter_limits.max_storage_textures_per_shader_stage as jint,
		glow::MAX_SHADER_STORAGE_BUFFER_BINDINGS => wgpu().adapter_limits.max_storage_buffers_per_shader_stage as jint,
		glow::MAX_COMBINED_TEXTURE_IMAGE_UNITS => wgpu().adapter_limits.max_sampled_textures_per_shader_stage as jint,
		glow::CONTEXT_PROFILE_MASK => GL_CONTEXT_CORE_PROFILE_BIT as jint,
		glow::DRAW_BUFFER => {
			if wgpu().bound_fbo == 0 {
				// Default framebuffer is bound, which corresponds to the window's back buffer.
				glow::BACK as jint
			} else {
				// An FBO is bound. The default draw buffer for an FBO is COLOR_ATTACHMENT0.
				// We don't yet track glDrawBuffer calls, so assume the default.
				glow::COLOR_ATTACHMENT0 as jint
			}
		}
		_ => todo!("getInteger(0x{pname:X})"),
	}
}

#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn get_float<'local>(_unowned_env: EnvUnowned<'local>, _this: JObject<'local>, pname: jint) -> jfloat {
	match pname as u32 {
		// Just report 16.0 as the max, if it's requested but the device doesn't support it then it
		// will just use the highest that it does support anyway, and 16.0 is the general max on
		// anything resembling modern hardware, or even older, anyway, and is webGPU default.
		glow::MAX_TEXTURE_MAX_ANISOTROPY => 16.0,
		_ => todo!("getFloat(0x{pname:X})"),
	}
}

#[jni_mangle("com.gtnewhorizons.angelica.glsm.backend.WGPURenderBackend")]
pub fn get_string<'local>(mut unowned_env: EnvUnowned<'local>, _this: JObject<'local>, pname: jint) -> jstring {
	unowned_env
		.with_env(|env| {
			let wgpu = wgpu();
			match pname as u32 {
				glow::VENDOR => env.new_string(format!(
					"{} ({})",
					&wgpu.adapter_info.driver, &wgpu.adapter_info.backend,
				)),
				glow::RENDERER => env.new_string(&wgpu.adapter_info.name),
				glow::VERSION => env.new_string(&wgpu.adapter_info.driver_info),
				glow::SHADING_LANGUAGE_VERSION => env.new_string("4.5.0"),
				_ => todo!("getString(0x{pname:X})"),
			}
		})
		.resolve::<ThrowRuntimeExAndDefault>()
		.as_raw()
}
