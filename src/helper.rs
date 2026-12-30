//! A separate process that has Windows make thumbnails, and gives it finished ones.
//!
//! It runs without administrator rights: all kinds of codecs read these files, and a broken file
//! should not be able to harm the drive.
//!
//! Windows has no way to put a thumbnail in its cache, but it asks the file itself for one. So it
//! gets a stand-in, which passes every question on to the real file except that one.

use crate::win::{self, Handle};
use std::{
    ffi::c_void,
    fs::{self, File},
    io::{self, BufRead, BufReader, Write},
    mem,
    os::windows::fs::MetadataExt,
    path::Path,
    ptr,
    sync::{
        Arc,
        atomic::{
            AtomicBool, AtomicU32,
            Ordering::{Relaxed, SeqCst},
        },
        mpsc::{Receiver, RecvTimeoutError, channel},
    },
    thread,
    time::{Duration, Instant},
};
use windows_sys::{
    Win32::{
        Foundation::{E_FAIL, E_NOINTERFACE, E_NOTIMPL, S_OK, SIZE},
        Graphics::{
            Gdi::{
                BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection,
                DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDIBits, HBITMAP,
            },
            GdiPlus::{
                BitmapData, EncoderParameter, EncoderParameterValueTypeLong, EncoderParameters,
                EncoderQuality, GdipBitmapLockBits, GdipBitmapUnlockBits,
                GdipCreateBitmapFromScan0, GdipCreateBitmapFromStream, GdipDisposeImage,
                GdipGetImageHeight, GdipGetImageWidth, GdipSaveImageToStream, GdiplusStartup,
                GdiplusStartupInput, GpBitmap, ImageLockModeRead, Rect,
            },
        },
        System::{
            Com::{CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx},
            Diagnostics::Debug::{
                SEM_FAILCRITICALERRORS, SEM_NOGPFAULTERRORBOX, SEM_NOOPENFILEERRORBOX, SetErrorMode,
            },
            Threading::TerminateProcess,
        },
        UI::Shell::{SHCreateItemFromParsingName, SHCreateMemStream},
    },
    core::{GUID, HRESULT},
};

/// The argument that starts a helper.
pub const HELPER: &str = "thumbnails";
/// Windows scales this one down for all smaller sizes.
const SIDE: u32 = 256;
/// Of JPEG. At this size, the difference with the original can't be seen.
const QUALITY: u32 = 90;
/// No thumbnail comes close to this.
const LARGEST: usize = 4 << 20;

/// The file that a finished thumbnail was made of.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct Original {
    pub size: u64,
    pub written: u64,
}

impl Original {
    /// What is at this path now.
    pub fn at(path: &str) -> io::Result<Self> {
        let file = fs::metadata(path)?;
        Ok(Self {
            size: file.file_size(),
            written: file.last_write_time(),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answer {
    /// Windows has it now, and this is what it looks like.
    Made(Vec<u8>),
    /// Windows didn't have it any more, but now it does.
    Given,
    /// Windows still had it.
    Known,
    /// There is no thumbnail for this file.
    Impossible,
    /// The helper crashed or hung.
    Lost,
    Stopped,
}

/// A process that does one thing at a time.
pub struct Helper {
    process: Handle,
    input: File,
    answers: Receiver<Answer>,
}

impl Helper {
    pub fn start(program: &Path) -> io::Result<Self> {
        let (process, input, output) = win::start_limited(program, HELPER)?;
        let (send, answers) = channel();
        thread::spawn(move || {
            let mut output = BufReader::new(output);
            while let Some(answer) = read_answer(&mut output) {
                if send.send(answer).is_err() {
                    break;
                }
            }
        });
        Ok(Self {
            process,
            input,
            answers,
        })
    }

    /// Has Windows make a thumbnail, unless it already has it.
    pub fn make(&mut self, path: &str, patience: Duration, stop: &AtomicBool) -> Answer {
        self.ask(path, Original::default(), &[], patience, stop)
    }

    /// Gives Windows a finished thumbnail, unless it already has one or the file has changed.
    pub fn give(
        &mut self,
        path: &str,
        original: Original,
        picture: &[u8],
        patience: Duration,
        stop: &AtomicBool,
    ) -> Answer {
        self.ask(path, original, picture, patience, stop)
    }

    fn ask(
        &mut self,
        path: &str,
        original: Original,
        picture: &[u8],
        patience: Duration,
        stop: &AtomicBool,
    ) -> Answer {
        let (length, Original { size, written }) = (picture.len(), original);
        let mut question = format!("{length} {size} {written} {path}\n").into_bytes();
        question.extend(picture);
        if self.input.write_all(&question).is_err() {
            return Answer::Lost;
        }
        let end = Instant::now() + patience;
        loop {
            match self.answers.recv_timeout(Duration::from_millis(200)) {
                Ok(answer) => return answer,
                Err(RecvTimeoutError::Disconnected) => return Answer::Lost,
                Err(RecvTimeoutError::Timeout) if stop.load(Relaxed) => return Answer::Stopped,
                Err(RecvTimeoutError::Timeout) if Instant::now() >= end => return Answer::Lost,
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        // It may be stuck in a codec, so asking nicely is not enough.
        unsafe { TerminateProcess(self.process.0, 0) };
    }
}

fn read_line(input: &mut impl BufRead) -> Option<String> {
    let mut line = String::new();
    let read = input.read_line(&mut line).ok()?;
    (read > 0).then(|| line.trim_end_matches('\n').into())
}

fn read_picture(input: &mut impl BufRead, length: &str) -> Option<Vec<u8>> {
    let length = length.parse().ok().filter(|&length| length <= LARGEST)?;
    let mut picture = vec![0; length];
    input.read_exact(&mut picture).ok()?;
    Some(picture)
}

fn read_question(input: &mut impl BufRead) -> Option<(String, Original, Vec<u8>)> {
    let line = read_line(input)?;
    let mut parts = line.splitn(4, ' ');
    let length = parts.next()?;
    let original = Original {
        size: parts.next()?.parse().ok()?,
        written: parts.next()?.parse().ok()?,
    };
    let path = parts.next()?.into();
    Some((path, original, read_picture(input, length)?))
}

fn read_answer(output: &mut impl BufRead) -> Option<Answer> {
    Some(match &*read_line(output)? {
        "given" => Answer::Given,
        "known" => Answer::Known,
        "none" => Answer::Impossible,
        length => Answer::Made(read_picture(output, length)?),
    })
}

/// What a helper does: reads questions, and answers each one. Ends when nobody asks anymore.
pub fn help() {
    unsafe {
        // No windows when a codec crashes.
        SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX | SEM_NOOPENFILEERRORBOX);
        CoInitializeEx(ptr::null(), COINIT_MULTITHREADED as u32);
        let (mut token, version) = (
            0,
            GdiplusStartupInput {
                GdiplusVersion: 1,
                ..Default::default()
            },
        );
        GdiplusStartup(&mut token, &version, ptr::null_mut());
    }
    let Some(windows) = Windows::new() else {
        return;
    };
    windows.get_ready();
    let (mut input, mut output) = (io::stdin().lock(), io::stdout());
    while let Some((path, original, picture)) = read_question(&mut input) {
        let answer = if !picture.is_empty() {
            windows.give(&path, original, &picture)
        } else {
            let made = windows.make(&path).filter(|made| made.len() <= LARGEST);
            made.map_or(Answer::Impossible, Answer::Made)
        };
        let bytes = match answer {
            Answer::Made(picture) => {
                [format!("{}\n", picture.len()).into_bytes(), picture].concat()
            }
            Answer::Given => b"given\n".to_vec(),
            Answer::Known => b"known\n".to_vec(),
            _ => b"none\n".to_vec(),
        };
        let sent = output.write_all(&bytes).and_then(|()| output.flush());
        if sent.is_err() {
            return;
        }
    }
}

const LOCAL_THUMBNAIL_CACHE: GUID = GUID::from_u128(0x50EF4544_AC9F_4A8E_B21B_8A26180DB13F);
const THUMBNAIL_CACHE: GUID = GUID::from_u128(0xF676C15D_596A_4CE2_8234_33996F445DB1);
const UNKNOWN: GUID = GUID::from_u128(0x00000000_0000_0000_C000_000000000046);
const SHELL_ITEM: GUID = GUID::from_u128(0x43826D1E_E718_42EE_BC55_A1E261C37BFE);
const SHELL_ITEM_2: GUID = GUID::from_u128(0x7E9FB0D3_919F_4307_AB2E_9B1860310C93);
const THUMBNAIL_PROVIDER: GUID = GUID::from_u128(0xE357FCCD_A995_4576_B01F_234630154E96);
/// What Windows asks a file for to get its thumbnail.
const THUMBNAIL_HANDLER: GUID = GUID::from_u128(0x7B2E650A_8E20_4F4A_B09E_6597AFC72FB0);
/// And this is for its contents.
const STREAM: GUID = GUID::from_u128(0x1CEBB3AB_7C10_499A_A417_92CA16C4CB83);
const JPEG: GUID = GUID::from_u128(0x557CF401_1A04_11D3_9A73_0000F81EF32E);
const PNG: GUID = GUID::from_u128(0x557CF406_1A04_11D3_9A73_0000F81EF32E);
/// Make it if needed, or only look for it.
const EXTRACT: u32 = 0;
const IN_CACHE_ONLY: u32 = 1;
/// Whether the last part of a color says how transparent it is.
const RGB: i32 = 1;
const ARGB: i32 = 2;
const PIXELS: i32 = 0x0002_2009;
const PIXELS_WITH_ALPHA: i32 = 0x0026_200A;

fn same(a: &GUID, b: &GUID) -> bool {
    (a.data1, a.data2, a.data3, a.data4) == (b.data1, b.data2, b.data3, b.data4)
}

type This = *mut c_void;

/// The start of every COM interface.
#[repr(C)]
struct Unknown {
    query_interface: unsafe extern "system" fn(This, *const GUID, *mut This) -> HRESULT,
    add_ref: unsafe extern "system" fn(This) -> u32,
    release: unsafe extern "system" fn(This) -> u32,
}

/// `IThumbnailCache`.
#[repr(C)]
struct ThumbnailCache {
    unknown: Unknown,
    get_thumbnail: unsafe extern "system" fn(
        this: This,
        item: This,
        size: u32,
        flags: u32,
        bitmap: *mut This,
        out_flags: *mut u32,
        id: *mut c_void,
    ) -> HRESULT,
}

/// `ISharedBitmap`.
#[repr(C)]
struct SharedBitmap {
    unknown: Unknown,
    get_shared_bitmap: unsafe extern "system" fn(This, *mut HBITMAP) -> HRESULT,
    get_size: unsafe extern "system" fn(This, *mut SIZE) -> HRESULT,
    get_format: unsafe extern "system" fn(This, *mut i32) -> HRESULT,
}

/// The start of `IStream`.
#[repr(C)]
struct Stream {
    unknown: Unknown,
    read: unsafe extern "system" fn(This, *mut c_void, u32, *mut u32) -> HRESULT,
    write: usize,
    seek: unsafe extern "system" fn(This, i64, u32, *mut u64) -> HRESULT,
}

/// An owned COM object.
struct Object(This);

impl Object {
    /// # Safety
    /// `T` has to be the interface that this object was made with.
    unsafe fn table<T>(&self) -> &T {
        unsafe { &**self.0.cast::<*const T>() }
    }
}

impl Drop for Object {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { (self.table::<Unknown>().release)(self.0) };
        }
    }
}

/// Windows' own thumbnail cache.
struct Windows(Object);

impl Windows {
    fn new() -> Option<Self> {
        let mut cache = ptr::null_mut();
        let result = unsafe {
            CoCreateInstance(
                &LOCAL_THUMBNAIL_CACHE,
                ptr::null_mut(),
                CLSCTX_INPROC_SERVER,
                &THUMBNAIL_CACHE,
                &mut cache,
            )
        };
        (result >= 0 && !cache.is_null()).then(|| Self(Object(cache)))
    }

    fn item(path: &str) -> Option<Object> {
        let mut item = Object(ptr::null_mut());
        let name = win::wide(path);
        let none = ptr::null_mut();
        let found =
            unsafe { SHCreateItemFromParsingName(name.as_ptr(), none, &SHELL_ITEM_2, &mut item.0) };
        (found >= 0 && !item.0.is_null()).then_some(item)
    }

    fn thumbnail(&self, item: &Object, flags: u32) -> Option<Object> {
        let mut bitmap = Object(ptr::null_mut());
        let result = unsafe {
            (self.0.table::<ThumbnailCache>().get_thumbnail)(
                self.0.0,
                item.0,
                SIDE,
                flags,
                &mut bitmap.0,
                ptr::null_mut(),
                ptr::null_mut(),
            )
        };
        (result >= 0 && !bitmap.0.is_null()).then_some(bitmap)
    }

    /// The first question takes Windows much longer than the next ones.
    ///
    /// It also has to be about a file on a normal drive. Some versions of Windows keep thumbnails
    /// of this drive under another name in a program that never looked at one, and Explorer
    /// always did.
    fn get_ready(&self) {
        let program = std::env::current_exe().unwrap_or_default();
        if let Some(item) = Self::item(&program.to_string_lossy()) {
            self.thumbnail(&item, IN_CACHE_ONLY);
        }
    }

    fn make(&self, path: &str) -> Option<Vec<u8>> {
        let item = Self::item(path)?;
        let mut bitmap = self.thumbnail(&item, EXTRACT)?;
        // Of a video, the first answer can be much larger than what Windows keeps.
        if size(&bitmap).is_some_and(|(width, height)| width.max(height) > SIDE as usize) {
            bitmap = self.thumbnail(&item, IN_CACHE_ONLY).unwrap_or(bitmap);
        }
        Picture::from_windows(&bitmap)?.encode()
    }

    fn give(&self, path: &str, original: Original, picture: &[u8]) -> Answer {
        let give = || {
            let real = Self::item(path)?;
            let known = self.thumbnail(&real, IN_CACHE_ONLY);
            let known = known.map_or(0, |bitmap| size(&bitmap).map_or(0, |(w, h)| w.max(h)));
            // A folder that was viewed with small icons can have smaller ones.
            if known >= SIDE as usize {
                return Some(Answer::Known);
            }
            let picture = Picture::decode(picture)?;
            if known >= picture.width.max(picture.height) {
                return Some(Answer::Known);
            }
            let stand_in = StandIn {
                real,
                path: path.into(),
                original,
                picture: Arc::new(picture),
            };
            let stand_in = OwnItem::create(&STAND_IN, stand_in);
            self.thumbnail(&stand_in, EXTRACT).map(|_| Answer::Given)
        };
        give().unwrap_or(Answer::Impossible)
    }
}

fn size(bitmap: &Object) -> Option<(usize, usize)> {
    let mut size = SIZE::default();
    let result = unsafe { (bitmap.table::<SharedBitmap>().get_size)(bitmap.0, &mut size) };
    let sides = (
        usize::try_from(size.cx).ok()?,
        usize::try_from(size.cy).ok()?,
    );
    (result >= 0 && sides.0 > 0 && sides.1 > 0).then_some(sides)
}

struct Picture {
    width: usize,
    height: usize,
    /// Whether parts of it are transparent.
    alpha: bool,
    /// From left to right, and from top to bottom.
    pixels: Vec<u32>,
}

fn header(width: usize, height: usize) -> BITMAPINFO {
    BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width as i32,
            // Negative means that it starts at the top.
            biHeight: -(height as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            ..Default::default()
        },
        ..Default::default()
    }
}

impl Picture {
    fn from_windows(bitmap: &Object) -> Option<Self> {
        let (width, height) = size(bitmap)?;
        if width * height > LARGEST {
            return None;
        }
        let mut pixels = vec![0u32; width * height];
        let mut format = 0;
        let copied = unsafe {
            let table = bitmap.table::<SharedBitmap>();
            (table.get_format)(bitmap.0, &mut format);
            // This one stays owned by the object.
            let mut handle = ptr::null_mut();
            if (table.get_shared_bitmap)(bitmap.0, &mut handle) < 0 {
                return None;
            }
            let context = CreateCompatibleDC(ptr::null_mut());
            let copied = GetDIBits(
                context,
                handle,
                0,
                height as u32,
                pixels.as_mut_ptr().cast(),
                &mut header(width, height),
                DIB_RGB_COLORS,
            );
            DeleteDC(context);
            copied
        };
        let alpha = format == ARGB && pixels.iter().any(|pixel| pixel >> 24 != 255);
        (copied == height as i32).then_some(Self {
            width,
            height,
            alpha,
            pixels,
        })
    }

    fn format(alpha: bool) -> i32 {
        if alpha { PIXELS_WITH_ALPHA } else { PIXELS }
    }

    /// JPEG, or PNG if parts of it are transparent.
    fn encode(&self) -> Option<Vec<u8>> {
        let quality = QUALITY;
        let options = EncoderParameters {
            Count: 1,
            Parameter: [EncoderParameter {
                Guid: EncoderQuality,
                NumberOfValues: 1,
                Type: EncoderParameterValueTypeLong as u32,
                Value: (&raw const quality).cast_mut().cast(),
            }],
        };
        let (encoder, options) = if self.alpha {
            (&PNG, ptr::null())
        } else {
            (&JPEG, &raw const options)
        };
        unsafe {
            let mut image = Image(ptr::null_mut());
            let made = GdipCreateBitmapFromScan0(
                self.width as i32,
                self.height as i32,
                self.width as i32 * 4,
                Self::format(self.alpha),
                self.pixels.as_ptr().cast(),
                &mut image.0,
            );
            let stream = Object(SHCreateMemStream(ptr::null(), 0));
            if made != 0 || stream.0.is_null() {
                return None;
            }
            if GdipSaveImageToStream(image.0.cast(), stream.0, encoder, options) != 0 {
                return None;
            }
            let table = stream.table::<Stream>();
            let mut length = 0;
            (table.seek)(stream.0, 0, 2, &mut length);
            (table.seek)(stream.0, 0, 0, ptr::null_mut());
            let mut bytes = vec![0; usize::try_from(length).ok().filter(|&n| n <= LARGEST)?];
            let mut read = 0;
            let result = (table.read)(
                stream.0,
                bytes.as_mut_ptr().cast(),
                bytes.len() as u32,
                &mut read,
            );
            (result >= 0 && read > 0 && read as usize == bytes.len()).then_some(bytes)
        }
    }

    fn decode(bytes: &[u8]) -> Option<Self> {
        let alpha = bytes.starts_with(b"\x89PNG");
        unsafe {
            let stream = Object(SHCreateMemStream(bytes.as_ptr(), bytes.len() as u32));
            if stream.0.is_null() {
                return None;
            }
            let mut image = Image(ptr::null_mut());
            let (mut width, mut height) = (0, 0);
            let failed = GdipCreateBitmapFromStream(stream.0, &mut image.0) != 0
                || GdipGetImageWidth(image.0.cast(), &mut width) != 0
                || GdipGetImageHeight(image.0.cast(), &mut height) != 0;
            let (width, height) = (width as usize, height as usize);
            if failed || width * height == 0 || width * height > LARGEST {
                return None;
            }
            let all = Rect {
                X: 0,
                Y: 0,
                Width: width as i32,
                Height: height as i32,
            };
            let mut data = BitmapData::default();
            let (mode, format) = (ImageLockModeRead as u32, Self::format(alpha));
            if GdipBitmapLockBits(image.0, &all, mode, format, &mut data) != 0 {
                return None;
            }
            let mut pixels = Vec::with_capacity(width * height);
            for row in 0..height {
                let start = data.Scan0.byte_offset(row as isize * data.Stride as isize);
                pixels.extend_from_slice(std::slice::from_raw_parts(start.cast::<u32>(), width));
            }
            GdipBitmapUnlockBits(image.0, &mut data);
            if !alpha {
                pixels.iter_mut().for_each(|pixel| *pixel |= 0xFF00_0000);
            }
            Some(Self {
                width,
                height,
                alpha,
                pixels,
            })
        }
    }

    /// A new bitmap, which belongs to whoever gets it.
    fn bitmap(&self) -> Option<HBITMAP> {
        unsafe {
            let mut bits = ptr::null_mut();
            let none = ptr::null_mut();
            let info = header(self.width, self.height);
            let bitmap = CreateDIBSection(none, &info, DIB_RGB_COLORS, &mut bits, none, 0);
            if bitmap.is_null() || bits.is_null() {
                DeleteObject(bitmap);
                return None;
            }
            ptr::copy_nonoverlapping(self.pixels.as_ptr(), bits.cast(), self.pixels.len());
            Some(bitmap)
        }
    }
}

/// An owned GDI+ image.
struct Image(*mut GpBitmap);

impl Drop for Image {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { GdipDisposeImage(self.0.cast()) };
        }
    }
}

/// A COM object of our own. The table has to come first.
#[repr(C)]
struct Own<Table: 'static, Data> {
    table: &'static Table,
    users: AtomicU32,
    data: Data,
}

impl<Table: 'static, Data> Own<Table, Data> {
    fn create(table: &'static Table, data: Data) -> Object {
        let users = AtomicU32::new(1);
        Object(Box::into_raw(Box::new(Self { table, users, data })).cast())
    }

    unsafe extern "system" fn add_ref(this: This) -> u32 {
        unsafe { &*this.cast::<Self>() }.users.fetch_add(1, SeqCst) + 1
    }

    unsafe extern "system" fn release(this: This) -> u32 {
        let left = unsafe { &*this.cast::<Self>() }.users.fetch_sub(1, SeqCst) - 1;
        if left == 0 {
            drop(unsafe { Box::from_raw(this.cast::<Self>()) });
        }
        left
    }
}

/// Passes a question on to the real file. `AT` is the place of the answer in the table, and the
/// number in the name is how many things it is about.
macro_rules! pass_on {
    ($($name:ident($($value:ident),+);)+) => {$(
        unsafe extern "system" fn $name<const AT: usize>(this: This, $($value: This),+) -> HRESULT {
            type Method = unsafe extern "system" fn(This, $(pass_on!(@$value)),+) -> HRESULT;
            unsafe {
                let real = StandIn::real(this);
                let table = *real.cast::<*const usize>();
                let method = mem::transmute::<usize, Method>(*table.add(AT));
                method(real, $($value),+)
            }
        }
    )+};
    (@$value:ident) => { This };
}

pass_on! {
    pass_1(a);
    pass_2(a, b);
    pass_3(a, b, c);
    pass_4(a, b, c, d);
    pass_5(a, b, c, d, e);
}

type Pass1 = unsafe extern "system" fn(This, This) -> HRESULT;
type Pass2 = unsafe extern "system" fn(This, This, This) -> HRESULT;
type Pass3 = unsafe extern "system" fn(This, This, This, This) -> HRESULT;
type Pass4 = unsafe extern "system" fn(This, This, This, This, This) -> HRESULT;
type Pass5 = unsafe extern "system" fn(This, This, This, This, This, This) -> HRESULT;

/// `IShellItem2`.
#[repr(C)]
struct ShellItem {
    unknown: Unknown,
    bind_to_handler:
        unsafe extern "system" fn(This, This, *const GUID, *const GUID, *mut This) -> HRESULT,
    get_parent: Pass1,
    get_display_name: Pass2,
    get_attributes: Pass2,
    compare: Pass3,
    get_property_store: Pass3,
    get_property_store_with_create_object: Pass4,
    get_property_store_for_keys: Pass5,
    get_property_description_list: Pass3,
    update: Pass1,
    /// `GetProperty`, and the same for one type each.
    get_property: [Pass2; 8],
}

/// Looks like the real file, but already has its thumbnail.
struct StandIn {
    real: Object,
    path: String,
    original: Original,
    picture: Arc<Picture>,
}

type OwnItem = Own<ShellItem, StandIn>;

static STAND_IN: ShellItem = ShellItem {
    unknown: Unknown {
        query_interface: StandIn::query_interface,
        add_ref: OwnItem::add_ref,
        release: OwnItem::release,
    },
    bind_to_handler: StandIn::bind_to_handler,
    get_parent: pass_1::<4>,
    get_display_name: pass_2::<5>,
    get_attributes: pass_2::<6>,
    compare: pass_3::<7>,
    get_property_store: pass_3::<8>,
    get_property_store_with_create_object: pass_4::<9>,
    get_property_store_for_keys: pass_5::<10>,
    get_property_description_list: pass_3::<11>,
    update: pass_1::<12>,
    get_property: [
        pass_2::<13>,
        pass_2::<14>,
        pass_2::<15>,
        pass_2::<16>,
        pass_2::<17>,
        pass_2::<18>,
        pass_2::<19>,
        pass_2::<20>,
    ],
};

impl StandIn {
    unsafe fn real(this: This) -> This {
        unsafe { &*this.cast::<OwnItem>() }.data.real.0
    }

    unsafe extern "system" fn query_interface(
        this: This,
        wanted: *const GUID,
        out: *mut This,
    ) -> HRESULT {
        unsafe {
            if [UNKNOWN, SHELL_ITEM, SHELL_ITEM_2]
                .iter()
                .any(|own| same(own, &*wanted))
            {
                OwnItem::add_ref(this);
                *out = this;
                return S_OK;
            }
            let real = &(*this.cast::<OwnItem>()).data.real;
            (real.table::<Unknown>().query_interface)(real.0, wanted, out)
        }
    }

    unsafe extern "system" fn bind_to_handler(
        this: This,
        context: This,
        handler: *const GUID,
        wanted: *const GUID,
        out: *mut This,
    ) -> HRESULT {
        unsafe {
            let own = &(*this.cast::<OwnItem>()).data;
            // Windows has already looked up the date to keep the thumbnail under. If that is a newer
            // one, this thumbnail is of the file before that, and it has to make its own.
            let is_same = || Original::at(&own.path).is_ok_and(|now| now == own.original);
            if same(&*handler, &THUMBNAIL_HANDLER) && is_same() {
                let provider = OwnProvider::create(&PROVIDER, own.picture.clone());
                return provide(provider.0, wanted, out);
            }
            if same(&*handler, &STREAM) && is_same() {
                // Windows looks for a preview in some kinds of files first. That would have to come
                // from the NAS, and it can do without.
                *out = ptr::null_mut();
                return E_NOTIMPL;
            }
            (own.real.table::<ShellItem>().bind_to_handler)(
                own.real.0, context, handler, wanted, out,
            )
        }
    }
}

/// `IThumbnailProvider`.
#[repr(C)]
struct ThumbnailProvider {
    unknown: Unknown,
    get_thumbnail: unsafe extern "system" fn(This, u32, *mut HBITMAP, *mut i32) -> HRESULT,
}

type OwnProvider = Own<ThumbnailProvider, Arc<Picture>>;

static PROVIDER: ThumbnailProvider = ThumbnailProvider {
    unknown: Unknown {
        query_interface: provide,
        add_ref: OwnProvider::add_ref,
        release: OwnProvider::release,
    },
    get_thumbnail,
};

unsafe extern "system" fn provide(this: This, wanted: *const GUID, out: *mut This) -> HRESULT {
    unsafe {
        let known = [UNKNOWN, THUMBNAIL_PROVIDER]
            .iter()
            .any(|own| same(own, &*wanted));
        *out = if known { this } else { ptr::null_mut() };
        if !known {
            return E_NOINTERFACE;
        }
        OwnProvider::add_ref(this);
        S_OK
    }
}

unsafe extern "system" fn get_thumbnail(
    this: This,
    _side: u32,
    bitmap: *mut HBITMAP,
    alpha: *mut i32,
) -> HRESULT {
    unsafe {
        let picture = &(*this.cast::<OwnProvider>()).data;
        let Some(made) = picture.bitmap() else {
            return E_FAIL;
        };
        *bitmap = made;
        *alpha = if picture.alpha { ARGB } else { RGB };
        S_OK
    }
}
