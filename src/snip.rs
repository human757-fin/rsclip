use anyhow::{ensure, Context, Result};
use std::{cell::RefCell, fs::{self, File}, io::BufWriter, mem::size_of, path::{Path, PathBuf}, sync::{atomic::{AtomicBool, Ordering}, mpsc, Arc}};
use windows::{core::{w, HSTRING, PCWSTR}, Win32::{
  Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
  Graphics::Gdi::*,
  System::LibraryLoader::GetModuleHandleW,
  UI::{HiDpi::{SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2},
    Input::KeyboardAndMouse::{SetCapture, ReleaseCapture, SetFocus, RegisterHotKey, UnregisterHotKey, MOD_NOREPEAT},
    WindowsAndMessaging::*},
}};

pub struct Session {
  pub result: mpsc::Receiver<Result<Option<PathBuf>>>,
  cancel: Arc<AtomicBool>,
}
impl Drop for Session { fn drop(&mut self) { self.cancel.store(true, Ordering::Relaxed); } }

pub fn start(folder: PathBuf, stream_proof: bool) -> Result<Session> {
  let (tx, result) = mpsc::channel();
  let cancel = Arc::new(AtomicBool::new(false));
  let cancelled = cancel.clone();
  std::thread::Builder::new().name("screenshot-selection".into()).spawn(move || {
    let outcome = select(&folder, cancelled, stream_proof);
    if let Err(error) = &outcome { crate::diagnostics::record("screenshot selection", &format!("{error:#}")); }
    let _ = tx.send(outcome);
  })?;
  Ok(Session { result, cancel })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Area { x: i32, y: i32, width: i32, height: i32 }
fn area(a: POINT, b: POINT, width: i32, height: i32) -> Area {
  let x1 = a.x.clamp(0, width); let y1 = a.y.clamp(0, height);
  let x2 = b.x.clamp(0, width); let y2 = b.y.clamp(0, height);
  Area { x: x1.min(x2), y: y1.min(y2), width: (x1-x2).abs(), height: (y1-y2).abs() }
}
struct Selector {
  left: i32, top: i32, width: i32, height: i32,
  pixels: Vec<u8>, dimmed: Vec<u8>, info: BITMAPINFO,
  anchor: Option<POINT>, cursor: POINT, dragging: bool, selected: Option<Area>,
  cancel: Arc<AtomicBool>,
}
impl Selector {
  unsafe fn capture(cancel: Arc<AtomicBool>) -> Result<Self> {
    let left = GetSystemMetrics(SM_XVIRTUALSCREEN); let top = GetSystemMetrics(SM_YVIRTUALSCREEN);
    let width = GetSystemMetrics(SM_CXVIRTUALSCREEN); let height = GetSystemMetrics(SM_CYVIRTUALSCREEN);
    ensure!(width > 0 && height > 0, "No desktop is available for screenshot selection");
    let bytes = (width as usize).checked_mul(height as usize).and_then(|n| n.checked_mul(4)).context("Desktop dimensions overflow")?;
    ensure!(bytes <= 256 * 1024 * 1024, "Desktop is too large for screenshot selection");
    let mut pixels = Vec::new(); pixels.try_reserve_exact(bytes)?; pixels.resize(bytes, 0);
    let mut info = BITMAPINFO { bmiHeader: BITMAPINFOHEADER {
      biSize: size_of::<BITMAPINFOHEADER>() as u32, biWidth: width, biHeight: -height,
      biPlanes: 1, biBitCount: 32, biCompression: BI_RGB.0, ..Default::default()
    }, ..Default::default() };
    let screen = GetDC(None);
    ensure!(!screen.is_invalid(), "Could not access the desktop");
    let memory = CreateCompatibleDC(screen);
    let bitmap = CreateCompatibleBitmap(screen, width, height);
    let previous = SelectObject(memory, bitmap);
    let copied = !memory.is_invalid() && !bitmap.is_invalid()
      && BitBlt(memory, 0, 0, width, height, screen, left, top, SRCCOPY | CAPTUREBLT).is_ok();
    SelectObject(memory, previous);
    let lines = if copied { GetDIBits(memory, bitmap, 0, height as u32, Some(pixels.as_mut_ptr().cast()), &mut info, DIB_RGB_COLORS) } else { 0 };
    let _ = DeleteObject(bitmap); let _ = DeleteDC(memory); ReleaseDC(None, screen);
    ensure!(lines == height, "Could not capture the desktop. Unlock Windows and try again.");
    let dimmed = pixels.iter().map(|value| value / 2).collect();
    Ok(Self { left, top, width, height, pixels, dimmed, info, anchor: None, cursor: POINT::default(), dragging: false, selected: None, cancel })
  }
  unsafe fn cursor(&self) -> POINT {
    let mut point = POINT::default();
    let _ = GetCursorPos(&mut point);
    POINT { x: (point.x-self.left).clamp(0,self.width), y: (point.y-self.top).clamp(0,self.height) }
  }
  unsafe fn paint(&self, window: HWND) {
    let mut paint = PAINTSTRUCT::default();
    let dc = BeginPaint(window, &mut paint);
    let draw = |pixels: &[u8]| {
      StretchDIBits(dc,0,0,self.width,self.height,0,0,self.width,self.height,Some(pixels.as_ptr().cast()),&self.info,DIB_RGB_COLORS,SRCCOPY);
    };
    draw(&self.dimmed);
    if let Some(anchor) = self.anchor {
      let a = area(anchor, self.cursor, self.width, self.height);
      let rect = RECT { left:a.x, top:a.y, right:a.x+a.width, bottom:a.y+a.height };
      let saved = SaveDC(dc);
      IntersectClipRect(dc,rect.left,rect.top,rect.right,rect.bottom);
      draw(&self.pixels);
      let _ = RestoreDC(dc,saved);
      let brush = CreateSolidBrush(COLORREF(0x00fc9d60));
      FrameRect(dc,&rect,brush); let _ = DeleteObject(brush);
    }
    // Primary-display origin is (0,0); virtual desktop coordinates can be negative.
    let mut hint = RECT { left:24-self.left, top:24-self.top, right:424-self.left, bottom:66-self.top };
    FillRect(dc,&hint,HBRUSH(GetStockObject(BLACK_BRUSH).0));
    SelectObject(dc,GetStockObject(DEFAULT_GUI_FONT)); SetBkMode(dc,TRANSPARENT); SetTextColor(dc,COLORREF(0x00ffffff));
    let text = if let Some(anchor) = self.anchor {
      let a = area(anchor,self.cursor,self.width,self.height);
      format!("{} x {} px  |  Release to save  |  Esc cancels",a.width,a.height)
    } else { "Drag to select an area  |  Esc cancels".into() };
    let mut text: Vec<u16> = text.encode_utf16().collect();
    DrawTextW(dc,&mut text,&mut hint,DT_CENTER | DT_VCENTER | DT_SINGLELINE);
    let _ = EndPaint(window,&paint);
  }
}

unsafe extern "system" fn procedure(window: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
  if message == WM_NCCREATE {
    let create = &*(lparam.0 as *const CREATESTRUCTW);
    SetWindowLongPtrW(window,GWLP_USERDATA,create.lpCreateParams as isize);
  }
  let pointer = GetWindowLongPtrW(window,GWLP_USERDATA) as *const RefCell<Selector>;
  if pointer.is_null() { return DefWindowProcW(window,message,wparam,lparam); }
  let cell = &*pointer;
  // Keep borrows short: focus/capture changes can synchronously re-enter this callback.
  let request_close = || { let _ = PostMessageW(window,WM_CLOSE,WPARAM(0),LPARAM(0)); };
  match message {
    WM_PAINT => { if let Ok(state) = cell.try_borrow() { state.paint(window); } }
    WM_ERASEBKGND => return LRESULT(1),
    WM_LBUTTONDOWN => {
      if let Ok(mut state) = cell.try_borrow_mut() { state.cursor = state.cursor(); state.anchor = Some(state.cursor); state.dragging = true; }
      SetCapture(window); let _ = InvalidateRect(window,None,false);
    }
    WM_MOUSEMOVE => {
      if let Ok(mut state) = cell.try_borrow_mut() {
        if state.dragging { state.cursor = state.cursor(); let _ = InvalidateRect(window,None,false); }
      }
    }
    WM_LBUTTONUP => {
      let finish = if let Ok(mut state) = cell.try_borrow_mut() {
        if state.dragging {
          state.dragging = false; state.cursor = state.cursor();
          let selected = state.anchor.map(|anchor| area(anchor,state.cursor,state.width,state.height));
          state.selected = selected.filter(|a| a.width >= 2 && a.height >= 2);
          state.selected.is_some()
        } else { false }
      } else { false };
      let _ = ReleaseCapture();
      if finish { request_close(); }
    }
    WM_KEYDOWN if wparam.0 == 0x1b => request_close(),
    WM_KILLFOCUS | WM_DISPLAYCHANGE => request_close(),
    WM_TIMER => { if cell.try_borrow().is_ok_and(|s| s.cancel.load(Ordering::Relaxed)) { request_close(); } }
    WM_CLOSE => { let _ = DestroyWindow(window); }
    WM_DESTROY => PostQuitMessage(0),
    _ => return DefWindowProcW(window,message,wparam,lparam),
  }
  LRESULT(0)
}

fn select(folder: &Path, cancel: Arc<AtomicBool>, stream_proof: bool) -> Result<Option<PathBuf>> {
  unsafe {
    let previous_dpi = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    let outcome = (|| -> Result<Option<PathBuf>> {
      let state = RefCell::new(Selector::capture(cancel)?);
      if state.borrow().cancel.load(Ordering::Relaxed) { return Ok(None); }
      let module = GetModuleHandleW(None)?;
      let instance = HINSTANCE(module.0);
      let name = HSTRING::from(format!("rsclip-snip-{}",uuid::Uuid::new_v4()));
      let class = WNDCLASSW { lpfnWndProc:Some(procedure), hInstance:instance, hCursor:LoadCursorW(None,IDC_CROSS)?, lpszClassName:PCWSTR(name.as_ptr()), ..Default::default() };
      ensure!(RegisterClassW(&class) != 0, "Could not register screenshot selector");
      let selected = (|| -> Result<Option<Area>> {
        let (left, top, width, height) = { let s = state.borrow(); (s.left,s.top,s.width,s.height) };
        let window = CreateWindowExW(WS_EX_TOPMOST | WS_EX_TOOLWINDOW,PCWSTR(name.as_ptr()),w!("Umbra Clips screenshot"),WS_POPUP,
          left,top,width,height,None,None,instance,Some((&state as *const RefCell<Selector>).cast()))?;
        if stream_proof { let _ = SetWindowDisplayAffinity(window,WDA_EXCLUDEFROMCAPTURE); }
        let _ = ShowWindow(window,SW_SHOW);
        let _ = SetForegroundWindow(window); let _ = SetFocus(window);
        SetTimer(window,1,100,None);
        let escape = RegisterHotKey(None,0x5a10,MOD_NOREPEAT,0x1b).is_ok();
        let mut msg = MSG::default();
        loop {
          let result = GetMessageW(&mut msg,None,0,0).0;
          if result <= 0 { break; }
          if msg.message == WM_HOTKEY && msg.wParam.0 == 0x5a10 { let _ = DestroyWindow(window); }
          else { let _ = TranslateMessage(&msg); DispatchMessageW(&msg); }
        }
        if escape { let _ = UnregisterHotKey(None,0x5a10); }
        if IsWindow(window).as_bool() { let _ = DestroyWindow(window); }
        Ok(state.borrow().selected)
      })();
      let _ = UnregisterClassW(PCWSTR(name.as_ptr()),instance);
      let Some(selected) = selected? else { return Ok(None); };
      let state = state.into_inner();
      if state.cancel.load(Ordering::Relaxed) { return Ok(None); }
      let path = save(folder,&state.pixels,state.width,state.height,selected)?;
      Ok(Some(path))
    })();
    if !previous_dpi.is_invalid() { SetThreadDpiAwarenessContext(previous_dpi); }
    outcome
  }
}

fn crop(pixels: &[u8], width: i32, height: i32, selected: Area) -> Result<Vec<u8>> {
  ensure!(selected.x >= 0 && selected.y >= 0 && selected.width > 0 && selected.height > 0
    && selected.x + selected.width <= width && selected.y + selected.height <= height, "Invalid screenshot selection");
  ensure!(pixels.len() == width as usize * height as usize * 4, "Invalid desktop bitmap");
  let mut rgba = Vec::with_capacity(selected.width as usize * selected.height as usize * 4);
  for y in selected.y..selected.y+selected.height {
    let start = (y as usize * width as usize + selected.x as usize) * 4;
    for bgra in pixels[start..start+selected.width as usize*4].chunks_exact(4) { rgba.extend_from_slice(&[bgra[2],bgra[1],bgra[0],255]); }
  }
  Ok(rgba)
}
fn save(folder: &Path, pixels: &[u8], width: i32, height: i32, selected: Area) -> Result<PathBuf> {
  let rgba = crop(pixels,width,height,selected)?;
  let name = format!("{} {}",chrono::Local::now().format("%Y-%m-%d %H-%M-%S"),&uuid::Uuid::new_v4().simple().to_string()[..4]);
  let path = folder.join(format!("{name}.png"));
  let temp = folder.join(format!(".{name}.png"));
  let outcome = (|| -> Result<()> {
    let mut encoder = png::Encoder::new(BufWriter::new(File::create(&temp)?),selected.width as u32,selected.height as u32);
    encoder.set_color(png::ColorType::Rgba); encoder.set_depth(png::BitDepth::Eight); encoder.set_compression(png::Compression::Fast);
    let mut writer = encoder.write_header()?; writer.write_image_data(&rgba)?; writer.finish()?;
    fs::rename(&temp,&path)?;
    Ok(())
  })();
  if let Err(error) = outcome { let _ = fs::remove_file(temp); return Err(error); }
  Ok(path)
}

#[cfg(test)]
mod tests {
  use super::*;
  #[test]
  fn selection_supports_reverse_drags_and_clamps_to_desktop() {
    assert_eq!(area(POINT{x:1800,y:900},POINT{x:200,y:100},3840,1080),Area{x:200,y:100,width:1600,height:800});
    assert_eq!(area(POINT{x:-10,y:100},POINT{x:5000,y:-10},3840,1080),Area{x:0,y:0,width:3840,height:100});
    let left = -1920;
    let screen = POINT{x:-1820,y:100};
    assert_eq!(area(POINT{x:screen.x-left,y:screen.y},POINT{x:1920-left,y:300},3840,1080),Area{x:100,y:100,width:3740,height:200});
  }
  #[test]
  fn png_contains_only_the_selected_pixels_with_correct_colors() -> Result<()> {
    let root = std::env::current_dir()?.join("target").join(format!("snip-test-{}",uuid::Uuid::new_v4()));
    fs::create_dir_all(&root)?;
    let mut bgra = Vec::new();
    for y in 0..3u8 { for x in 0..4u8 { bgra.extend_from_slice(&[x,y,128,0]); } }
    let selected = Area{x:1,y:1,width:2,height:2};
    let expected = vec![128,1,1,255,128,1,2,255,128,2,1,255,128,2,2,255];
    assert_eq!(crop(&bgra,4,3,selected)?,expected);
    assert!(crop(&bgra,4,3,Area{x:3,y:0,width:2,height:1}).is_err());
    let path = save(&root,&bgra,4,3,selected)?;
    assert!(crate::recorder::valid_media(path.file_name().unwrap().to_str().unwrap()));
    let mut reader = png::Decoder::new(std::io::BufReader::new(File::open(&path)?)).read_info()?;
    let mut bytes = vec![0;reader.output_buffer_size().unwrap()];
    let info = reader.next_frame(&mut bytes)?;
    assert_eq!((info.width,info.height),(2,2));
    assert_eq!(&bytes[..info.buffer_size()],expected.as_slice());
    fs::remove_dir_all(root)?;
    Ok(())
  }
  #[test]
  fn closing_a_session_requests_cancellation() {
    let (_tx,result) = mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    drop(Session{result,cancel:cancel.clone()});
    assert!(cancel.load(Ordering::Relaxed));
  }
}
