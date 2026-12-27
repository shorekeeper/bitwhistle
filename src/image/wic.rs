//! Bounded image decoding through Windows Imaging Component.
//!
//! Each Codec owns a COM initialization lease on the calling worker thread. The factory and intermediate interface references are released before that lease. Only owned pixel vectors leave the codec.
//!
//! Interface calls use slots from the published COM vtables, counted with the three inherited IUnknown entries. Each call supplies the system calling convention and the signature of its specific interface.
//!
//! Input is copied into an OLE memory stream that owns its HGLOBAL and releases it with its last reference. A decoder reads that copy.
//!
//! Decoding selects the Microsoft vendor, reads the first frame and converts it to 32-bit BGRA. Dimensions and pixel count are checked before raster allocation. Alpha is composited onto white; the result is opaque top-down RGBA. Pixels are returned in stored orientation with stored colour values.

use std::ffi::c_void;
use std::marker::PhantomData;
use std::rc::Rc;

use crate::core::{Error, Result};

use super::bmp::Bitmap;

#[repr(C)]
#[derive(Clone, Copy)]
struct Guid {
    first: u32,
    second: u16,
    third: u16,
    tail: [u8; 8],
}

const FACTORY_CLASS: Guid = Guid {
    first: 0xCACAF262, second: 0x9370, third: 0x4615,
    tail: [0xA1, 0x3B, 0x9F, 0x55, 0x39, 0xDA, 0x4C, 0x0A],
};
const FACTORY_INTERFACE: Guid = Guid {
    first: 0xEC5EC8A9, second: 0xC395, third: 0x4314,
    tail: [0x9C, 0x77, 0x54, 0xD7, 0xA9, 0x35, 0xFF, 0x70],
};
const MICROSOFT_VENDOR: Guid = Guid {
    first: 0xF0E749CA, second: 0xEDEF, third: 0x4589,
    tail: [0xA7, 0x3A, 0xEE, 0x0E, 0x62, 0x6A, 0x2A, 0x2B],
};
/// GUID_WICPixelFormat32bppBGRA.
const BGRA32: Guid = Guid {
    first: 0x6FDDC324, second: 0x4E03, third: 0x4BFE,
    tail: [0xB1, 0x85, 0x3D, 0x77, 0x76, 0x8D, 0xC9, 0x0F],
};

type Native = *mut c_void;
type Hresult = i32;

#[link(name = "ole32.dll", kind = "raw-dylib", modifiers = "+verbatim")]
extern "system" {
    fn CoInitializeEx(reserved: Native, flags: u32) -> Hresult;
    fn CoUninitialize();
    fn CoCreateInstance(
        class: *const Guid,
        outer: Native,
        context: u32,
        interface: *const Guid,
        object: *mut Native,
    ) -> Hresult;
    fn CreateStreamOnHGlobal(memory: Native, delete_on_release: i32, stream: *mut Native) -> Hresult;
}

fn check(operation: &str, result: Hresult) -> Result<()> {
    if result >= 0 {
        Ok(())
    } else {
        Err(Error::with_code(
            crate::core::error::Category::Data,
            format!("{} failed", operation),
            result as i64,
        ))
    }
}

/// Initialization is balanced for both S_OK and S_FALSE.
/// An incompatible pre-existing apartment is reported as an error. The lease is thread-affine; Rc in PhantomData prevents transferring it to another thread even though it carries no native pointer.
struct Apartment(PhantomData<Rc<()>>);

impl Apartment {
    fn new() -> Result<Self> {
        check("CoInitializeEx", unsafe { CoInitializeEx(std::ptr::null_mut(), 0) })?;
        Ok(Self(PhantomData))
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize(); }
    }
}

#[repr(C)]
struct Interface {
    table: *const *const c_void,
}

/// One owned interface reference. Failed construction also releases any non-null output reference returned by the native call.
struct Com(Native);

impl Com {
    fn created(operation: &str, result: Hresult, pointer: Native) -> Result<Self> {
        let value = Self(pointer);
        check(operation, result)?;
        if pointer.is_null() {
            return Err(Error::data(format!("{} returned a null interface", operation)));
        }
        Ok(value)
    }

    /// The private caller must supply the slot and signature of this interface.
    /// Native COM interfaces keep their vtables alive for the reference lifetime. Function-pointer representation is checked before conversion.
    unsafe fn method<F: Copy>(&self, slot: usize) -> F {
        assert!(!self.0.is_null());
        assert_eq!(std::mem::size_of::<F>(), std::mem::size_of::<Native>());
        let interface = self.0 as *const Interface;
        let address = *(*interface).table.add(slot);
        assert!(!address.is_null());
        std::mem::transmute_copy(&address)
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        if !self.0.is_null() {
            type Release = unsafe extern "system" fn(Native) -> u32;
            unsafe {
                let release: Release = self.method(2);
                release(self.0);
            }
        }
    }
}

/// IStream memory image holding a copy of the encoded input.
struct Stream(Com);

impl Stream {
    fn new() -> Result<Self> {
        let mut pointer = std::ptr::null_mut();
        let result = unsafe { CreateStreamOnHGlobal(std::ptr::null_mut(), 1, &mut pointer) };
        Ok(Self(Com::created("CreateStreamOnHGlobal", result, pointer)?))
    }

    fn seek(&self, distance: i64, origin: u32) -> Result<u64> {
        type Seek = unsafe extern "system" fn(Native, i64, u32, *mut u64) -> Hresult;
        let mut position = 0u64;
        let result = unsafe {
            let seek: Seek = self.0.method(5);
            seek(self.0.0, distance, origin, &mut position)
        };
        check("IStream::Seek", result)?;
        Ok(position)
    }

    /// Writes the complete input and rewinds, so a decoder starts at byte zero.
    fn write(&self, bytes: &[u8]) -> Result<()> {
        type Write = unsafe extern "system" fn(Native, *const c_void, u32, *mut u32) -> Hresult;
        let count = u32::try_from(bytes.len())
            .map_err(|_| Error::data("image stream exceeds native byte count"))?;
        let mut written = 0;
        let result = unsafe {
            let write: Write = self.0.method(4);
            write(self.0.0, bytes.as_ptr() as *const c_void, count, &mut written)
        };
        check("IStream::Write", result)?;
        if written != count {
            return Err(Error::data("image stream write was incomplete"));
        }
        self.seek(0, 0)?;
        Ok(())
    }
}

pub struct Codec {
    // Fields drop in declaration order. COM references precede the apartment.
    factory: Com,
    _apartment: Apartment,
}

impl Codec {
    pub fn new() -> Result<Self> {
        let apartment = Apartment::new()?;
        let mut pointer = std::ptr::null_mut();
        let result = unsafe {
            CoCreateInstance(
                &FACTORY_CLASS, std::ptr::null_mut(), 1, &FACTORY_INTERFACE, &mut pointer,
            )
        };
        let factory = Com::created("WIC imaging factory", result, pointer)?;
        Ok(Self { factory, _apartment: apartment })
    }

    /// Decodes the first frame through the Microsoft WIC vendor.
    /// maximum_side and maximum_pixels are checked before CopyPixels allocates its output.
    pub fn decode(&self, bytes: &[u8], maximum_side: usize, maximum_pixels: usize) -> Result<Bitmap> {
        if bytes.is_empty() || bytes.len() > 64 * 1024 * 1024 {
            return Err(Error::data("image input is empty or exceeds 64 MiB"));
        }

        let stream = Stream::new()?;
        stream.write(bytes)?;

        type CreateDecoder = unsafe extern "system" fn(
            Native, Native, *const Guid, u32, *mut Native,
        ) -> Hresult;
        let mut pointer = std::ptr::null_mut();
        let result = unsafe {
            let create: CreateDecoder = self.factory.method(4);
            create(self.factory.0, stream.0.0, &MICROSOFT_VENDOR, 0, &mut pointer)
        };
        let decoder = Com::created("WIC decoder from stream", result, pointer)?;

        type GetFrame = unsafe extern "system" fn(Native, u32, *mut Native) -> Hresult;
        pointer = std::ptr::null_mut();
        let result = unsafe {
            let frame: GetFrame = decoder.method(13);
            frame(decoder.0, 0, &mut pointer)
        };
        let frame = Com::created("WIC frame zero", result, pointer)?;

        type GetSize = unsafe extern "system" fn(Native, *mut u32, *mut u32) -> Hresult;
        let mut width = 0;
        let mut height = 0;
        let result = unsafe {
            let get_size: GetSize = frame.method(3);
            get_size(frame.0, &mut width, &mut height)
        };
        check("WIC frame size", result)?;

        let width = width as usize;
        let height = height as usize;
        let count = width.checked_mul(height).filter(|count| *count <= maximum_pixels);
        if width == 0 || height == 0 || width > maximum_side || height > maximum_side
            || count.is_none()
        {
            return Err(Error::data("image dimensions exceed decoder limits"));
        }

        type CreateConverter = unsafe extern "system" fn(Native, *mut Native) -> Hresult;
        pointer = std::ptr::null_mut();
        let result = unsafe {
            let create: CreateConverter = self.factory.method(10);
            create(self.factory.0, &mut pointer)
        };
        let converter = Com::created("WIC format converter", result, pointer)?;

        type InitializeConverter = unsafe extern "system" fn(
            Native, Native, *const Guid, u32, Native, f64, u32,
        ) -> Hresult;
        let result = unsafe {
            let initialize: InitializeConverter = converter.method(8);
            initialize(converter.0, frame.0, &BGRA32, 0, std::ptr::null_mut(), 0.0, 0)
        };
        check("WIC BGRA conversion", result)?;

        type CopyPixels = unsafe extern "system" fn(
            Native, *const c_void, u32, u32, *mut u8,
        ) -> Hresult;
        let mut pixels = vec![0u8; count.unwrap() * 4];
        let result = unsafe {
            let copy: CopyPixels = converter.method(7);
            copy(
                converter.0, std::ptr::null(), (width * 4) as u32,
                pixels.len() as u32, pixels.as_mut_ptr(),
            )
        };
        check("WIC CopyPixels", result)?;

        // Straight alpha over white, then BGRA to opaque RGBA in place.
        for pixel in pixels.chunks_exact_mut(4) {
            let alpha = pixel[3] as u32;
            let red = (pixel[2] as u32 * alpha + 255 * (255 - alpha) + 127) / 255;
            let green = (pixel[1] as u32 * alpha + 255 * (255 - alpha) + 127) / 255;
            let blue = (pixel[0] as u32 * alpha + 255 * (255 - alpha) + 127) / 255;
            pixel.copy_from_slice(&[red as u8, green as u8, blue as u8, 255]);
        }

        Ok(Bitmap { width, height, rgba: pixels })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interface_identifiers_have_the_native_size() {
        assert_eq!(std::mem::size_of::<Guid>(), 16);
        assert_eq!(BGRA32.tail[7], 0x0F);
    }
}