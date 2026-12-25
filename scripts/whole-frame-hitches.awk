# Source hitches advance RTP and arrival together. A packet stall moves
# only the time at which a picture can be decoded. Do not conflate them.
BEGIN {
    split("30 40 60 90 116", rates)
    split("60 90 116 75 105 60", sequence)
    split("30 40 60 75 60 40", low)
    for (r=1; r<=5; r++) {
        fps=rates[r]
        for (kind=0; kind<=7; kind++) {
            if (kind==6 && fps!=116) continue
            if (fps<60 && kind>3 && kind<=6) continue
            step=0
            for (i=1; i<=1200; i++) {
                step+=1+(kind>=3 && kind<=6 && i%100==50 ? (kind==6 ? 6 : kind-2) : 0)
                ticks=int(step*90000/fps+0.5)
                if (i%40==20 && kind<3) ticks+=(kind==0 ? 45 : (kind==1 ? -45 : 0))
                if (i%40==20 && kind==7) ticks+=90
                first=1000000+int((ticks*100+4)/9)
                ready=first+1400+(kind==2 && i%40==20 ? 11000 : 0)
                print "game-" fps "-" kind,i,ticks,first,ready,0,5600,3100,4600,300,8333,fps
            }
        }
    }
    for (mode=0; mode<4; mode++) {
        clock=0
        for (i=0; i<3600; i++) {
            u=(i%1200)-600
            idx=int(i/40)%6+1
            fps=(mode%2 ? 116-(mode==1 ? 56 : 86)*(u<0 ? -u : u)/600 :
                          (mode==0 ? sequence[idx] : low[idx]))
            clock+=90000/fps
            ticks=int(clock+0.5)
            first=1000000+int((ticks*100+4)/9)
            print (mode%2 ? "ramp" : "steps") (mode>=2 ? "-low" : ""),i+1,ticks,first,first+1400,0,5600,3100,4600,300,8333
        }
    }
}
