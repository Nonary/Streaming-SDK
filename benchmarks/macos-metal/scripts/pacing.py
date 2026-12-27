"""Cadence experiments. usage: pacing.py OUT BLOCKS SECONDS MODES CONFIG..., config = name:variant[:flag...]"""
import json,sys,random,subprocess,os,time
from pathlib import Path
B=Path(os.environ.get("BENCH_WORK", Path(__file__).resolve().parent.parent / "work")).resolve()
M={"1440p60":(2560,1440,60),"1440p120":(2560,1440,120),"4k60":(3840,2160,60),"4k120":(3840,2160,120)}
out=B/sys.argv[1];out.mkdir(parents=True,exist_ok=True);n=int(sys.argv[2]);sec=float(sys.argv[3]);modes=sys.argv[4].split(",")
cf=[c.split(":") for c in sys.argv[5:]];rng=random.Random(7)
sys.path.insert(0,str(Path(__file__).resolve().parent))
from run import busy_percent
env={k:v for k,v in os.environ.items() if not k.startswith(("DYLD_","SDL_","MTL_","METAL_"))};env.update(HOME=str(out),XDG_CONFIG_HOME=str(out/"config"),SDL_AUDIODRIVER="dummy")
for b in range(1,n+1):
    jobs=[(m,c) for m in modes for c in cf];rng.shuffle(jobs)
    for m,(name,var,*flags) in jobs:
        f=out/f"{b}-{m}-{name}.json"
        if f.exists():continue
        w,h,fps=M[m];pre=[]
        if flags and flags[0].startswith("taskpolicy"):pre=["/usr/sbin/taskpolicy","-c",flags.pop(0).split("=")[1]]
        cmd=pre+[str(B/"app/MacOS/standalone-client"),"bench-video",str(B/f"clips/{m}-8.h265au"),f"--variant={var}",f"--mode={w}x{h}x{fps}","--profile=hevc",f"--frames={round(sec*fps)}",f"--warmup-frames={3*fps}",f"--out={f}.tmp",*("--"+x for x in flags)]
        for _ in range(30):
            busy=busy_percent(1.0)
            if busy<30:break
        else: print("BUSY",f.name,round(busy),flush=True)
        try: p=subprocess.run(cmd,env=env,capture_output=True,text=True,timeout=sec+60)
        except subprocess.TimeoutExpired: print("TIMEOUT",f.name,flush=True);continue
        if p.returncode: print("FAIL",f.name,(p.stdout+p.stderr)[-600:],flush=True);continue
        with open(out/"load.txt","a") as l:l.write(f"{f.name} {busy:.1f}\n")
        os.replace(f"{f}.tmp",f)
print("done",flush=True)
