# Fixed ground truth: 301 seconds from first to last presentation. Run
# each profile with SOOKI_REPLAY_FPS set to the same requested fps.
BEGIN {
    if (fps <= 0 || hz <= fps) exit 2
    for (kind=0; kind<=(overload ? 2 : 1); kind++) {
        for (i=0; i<=fps*301; i++) {
            rtp=int(i*90000/fps+0.5)
            first=1000000+int((rtp*100+4)/9)
            late=(kind && i%40==20 ? 12000 : 0)
            gpu=(kind==2 ? (i%80==21 ? 8500 : 2600+i%7*125) : 3000)
            print fps "-" hz "-" kind,i+1,rtp,first,first+1400+late,0,gpu,2300,1300,300,int(1000000/hz),fps
        }
    }
}
