"""Windows map stress probe. Arguments: exe, vulkan/gl, document, new output directory.
Requires Pillow and psutil. Runs only on explicit invocation.
"""
import ctypes as c, ctypes.wintypes as w,sys,time,os,subprocess as sp,psutil,re,json,zlib
from PIL import ImageGrab
from pathlib import Path
u=c.windll.user32
u.SetProcessDpiAwarenessContext(c.c_void_p(-4))
def available():
    a=(c.c_ulonglong*8)()
    a[0]=64
    if not c.windll.kernel32.GlobalMemoryStatusEx(a): raise OSError()
    return a[4]>>20
print("initial commit headroom",available(),flush=True)
if available()<2800:sys.exit('low initial headroom')
if any(pr.name().lower() in ('cargo.exe','rustc.exe','tracedraw.exe') for pr in psutil.process_iter()):sys.exit('busy')
exe=Path(sys.argv[1]).resolve(strict=True)
api=sys.argv[2]
if api not in ('vulkan','gl'):sys.exit('invalid backend')
base=Path(sys.argv[4]).resolve()
base.mkdir()
(base/'settings.json').write_text('{"check_updates":false,"update_check_asked":true,"window_maximized":false,"window_size":[800.0,560.0],"smooth_zoom":false,"pan_inertia":false,"zoom_wheel_speed":false,"show_text_frames":false}')
log=base/'tracedraw.log'
doc=str(Path(sys.argv[3]).resolve(strict=True))
si=sp.STARTUPINFO();si.dwFlags=sp.STARTF_USESHOWWINDOW;si.wShowWindow=0
env=dict(os.environ,TRACEDRAW_CONFIG_DIR=str(base),TRACEDRAW_EXTREME_BACKEND=api,TRACEDRAW_EDGE_TRACE='1',RUST_LOG='info,tracedraw::frame_stats=debug')
env['RAYON_NUM_THREADS']='2'
p=sp.Popen([str(exe),'--new-instance','--no-splash','--renderer=hardware',doc],startupinfo=si,env=env)
proc=psutil.Process(p.pid)
import threading
def guard():
    while p.poll() is None:
        a=(c.c_ulonglong*8)()
        a[0]=64
        if c.windll.kernel32.GlobalMemoryStatusEx(a) and a[4] < 512*1048576:
            print('Memory stop',a[4]>>20,flush=True)
            p.terminate()
            return
        time.sleep(.2)
threading.Thread(target=guard,daemon=True).start()
clock=time.perf_counter
start=clock()
print(base,p.pid,flush=True)
def window():
    found=[]
    @c.WINFUNCTYPE(w.BOOL,w.HWND,w.LPARAM)
    def cb(hwnd,param):
        pid=w.DWORD()
        u.GetWindowThreadProcessId(hwnd,c.byref(pid))
        if pid.value==p.pid:
            r=w.RECT();u.GetClientRect(hwnd,c.byref(r))
            if r.right>=600:found.append((r.right*r.bottom,hwnd,r.right,r.bottom))
        return True
    u.EnumWindows(cb,0)
    return max(found) if found else None
def pack(x,y):return (x&65535)|((y&65535)<<16)
def post(msg,flags=0,dx=0,dy=0):
    if not u.PostMessageW(h,msg,flags,pack(x+dx,y+dy)):raise RuntimeError('post')
def action(name,steps):
    if name=='initial':return
    for i in range(4):
        post(512,0,1-i%2,0);u.PostMessageW(h,15,0,0);time.sleep(.02)
    if name in ('zoom','back'):
        pt=w.POINT(x,y);u.ClientToScreen(h,c.byref(pt))
        for i in range(abs(steps)):
            post(512,0,1,0);post(512)
            u.PostMessageW(h,522,(120 if name=='zoom' else -120)<<16,pack(pt.x,pt.y))
            u.PostMessageW(h,15,0,0)
            time.sleep(.12)
    else:
        post(512,0,1,0);post(512);post(519,16);u.PostMessageW(h,15,0,0)
        for i in range(1,17):
            s=i if name=='pan' else -i
            post(512,16,round(459*s*steps/16),round(367*s*steps/16))
            u.PostMessageW(h,15,0,0)
            time.sleep(.06)
        post(512,16,round(459*s*steps/16),round(367*s*steps/16));post(520,0,round(459*s*steps/16),round(367*s*steps/16));u.PostMessageW(h,15,0,0)
def read():return log.read_text(errors='replace') if log.exists() else ''
h=None
try:
    while not window() and clock()-start<45 and p.poll() is None:time.sleep(.25)
    if not window():sys.exit('no test window')
    _,h,W,H=window()
    u.ShowWindowAsync(h,4)
    time.sleep(2)
    _,h,W,H=window()
    x,y=W//3,H//2
    print(W,H,flush=True)
    while clock()-start<32 and p.poll() is None:time.sleep(.25)
    if p.poll() is not None:sys.exit('early exit')
    if "--visible" in sys.argv:
        u.SetWindowPos(h,-1,0,0,0,0,1|2|16|64)
        time.sleep(.7)
    before=0
    baseline=read()
    if "window was made with Hardware" not in baseline:sys.exit('backend not identified')
    print(next(l for l in baseline.splitlines() if "window was made with" in l),flush=True)
    if "wheel ms=" in baseline:sys.exit('input before measurement')
    def clean(scene):
        return [tuple(map(float,entry)) for entry in re.findall(r"extreme ready ms=\d+ camera=Camera \{ zoom: ([0-9.e+-]+), x: ([0-9.e+-]+), y: ([0-9.e+-]+) \} slot=\d+ current=true",scene)]
    for pr in [p]:
        if pr.poll() is not None:sys.exit('early exit')

    route=[('initial',0)]
    for boundary in (16,21):
        route.append(('zoom',boundary-1))
        for fraction in (.5,1):
            route.extend([('zoom',1),('pan',fraction),('reverse',fraction),('back',1)])
        route.append(('back',boundary-1))
    for i,(name,steps) in enumerate(route):
        pt=w.POINT(x,y);u.ClientToScreen(h,c.byref(pt))
        covered=u.WindowFromPoint(pt)!=h
        prior=read()
        samples=[]
        stop=threading.Event()
        def record():
            while not stop.is_set():
                with ImageGrab.grab(window=h) as shot:
                    if len(samples)%3==0:
                        thumb=shot.copy()
                        thumb.thumbnail((320,224))
                        thumb.save(base/f'probe-{i}-{len(samples)}.png',compress_level=1)
                    samples.append((round((clock()-t)*1000),zlib.crc32(shot.tobytes()),u.WindowFromPoint(pt)!=h))
                stop.wait(.05)
        t=clock()
        observer=threading.Thread(target=record,daemon=True)
        observer.start()
        try:action(name,steps)
        finally:
            end=clock()
            stop.set()
            observer.join()
        last=0;change=None;peak=0
        while True:
            if p.poll() is not None:sys.exit('test instance exited')
            frame=ImageGrab.grab(window=h)
            crop=frame.crop((100,235,500,535))
            crc=zlib.crc32(crop.tobytes())
            now=clock()
            if crc!=last:last=crc;change=now
            mem=proc.memory_info()
            peak=max(peak,mem.rss)
            if now-end>4 or (now-end>2 and now-change>1 and crc!=before):break
            crop.close()
            frame.close()
            time.sleep(.055)
        data=read()
        segment=data[len(prior):]
        turns=sum(map(float,re.findall(r'wheel ms=\d+ notches=([-0-9.]+)',segment)))
        expected={'zoom':steps,'back':-steps}.get(name,0)
        views=clean(data)
        row=dict(i=i,action=name,covered=covered,turns=turns,expected=expected,camera=views[-1:] or None,first_delta=crc!=before,
            elapsed=round((change-t)*1000) if crc!=before else None,tail=round((change-end)*1000) if crc!=before else None,crc=crc,rss=round(mem.rss/1048576),peak=round(mem.peak_wset/1048576),free=available(),offset=len(data),
            starts=segment.count('render start ms='),full=segment.count('work=Full'),tiles=segment.count('work=Tiles'),
            hits=segment.count('restore level ms=')+segment.count('resident ms='),decode=sum(map(int,re.findall(r'decode_us=(\d+)',segment))),switch=segment.count('texture retention ms='))
        def times(pattern):
            return [int(v) for v in re.findall(pattern,segment)]
        wheel=times(r'wheel ms=(\d+)')
        gpu=times(r'extreme ready ms=(\d+).*current=true')
        cpu=times(r'render end ms=(\d+).*ready=true.*layer=underlay')
        row.update(samples=samples,gesture_ms=round((end-t)*1000),
            cpu_ms_after_wheel=cpu[-1]-wheel[-1] if wheel and cpu and cpu[-1]>=wheel[-1] else None,
            gpu_ms_after_wheel=gpu[-1]-wheel[-1] if wheel and gpu and gpu[-1]>=wheel[-1] else None,
            incomplete=segment.count('extreme incomplete bitmap'),stale=segment.count('current=false'),
            private_mib=round(mem.private/1048576),visual_valid=bool(samples) and not covered and not any(x[2] for x in samples) and crc!=before)
        print(i,name,covered,turns,row["camera"],row["tail"],crc,row["peak"],flush=True)
        with (base/'stats.jsonl').open('a') as f:print(json.dumps(row),file=f)
        frame.save(base/(str(i)+name+'.png'))
        crop.close()
        frame.close()
        if i and (turns!=expected or crc==before):
            print('unconfirmed input, rejecting series',flush=True)
            break
        before=crc
finally:
    if h and p.poll() is None:u.PostMessageW(h,16,0,0)
    p.wait(timeout=15)
