// Search current-to-previous in full source pixels. FSR consumes the
// half-displacement. Opposite integer offsets miss every odd translation.
// Both RGBA16F grids store xy in source pixels and z in normalized luma
// error. Candidate w holds the cost of zero motion, or zero for a confirmed
// constant step. In the resolved grid, the sign of w selects retiming
// (+) or a fixed step (-). Its magnitude stores one plus original luma.
// Zero means no usable motion.
// Settings::FieldUse in present.cpp
const int Adjacent = 1, Recheck = 2;

// Projecting a fractional step across several originals magnifies
// subpixel errors. Average a small area for this comparison only.
float pathSignal(vec2 p) {
    vec2 d = vec2(1.)/MotionSize();
    vec2 uv = p*d;
    vec2 crossStep = vec2(d.x,-d.y);
    return (textureLod(planes[0],uv+d,0.).r + textureLod(planes[0],uv-d,0.).r +
            textureLod(planes[0],uv+crossStep,0.).r + textureLod(planes[0],uv-crossStep,0.).r)*.25;
}

// At 4K the same pan travels 1.5 times as many source pixels as at
// 1440p. Leave the lower-resolution search and ordinary corrections alone.
bool wideProjection() {
    return intervalRatio<0. && any(greaterThan(MotionSize(),ivec2(2560,1440)));
}

struct Patch { vec4 a, b; };
vec2 tileCenter(ivec2 tile) {
    // Limit the last partial tile. The sampler clamps the patch at edges.
    return min(tile*tileSize()+tileSize()/2, max(MotionSize()-ivec2(8),ivec2(0)));
}

Patch samplePatch(sampler2D plane, vec2 p) {
    vec2 stride = 1./MotionSize();
    return Patch(
        vec4(textureLod(plane, p*stride, 0.).r,
             textureLod(plane, (p+vec2(5,3))*stride, 0.).r,
             textureLod(plane, (p+vec2(-5,4))*stride, 0.).r,
             textureLod(plane, (p+vec2(2,-6))*stride, 0.).r),
        vec4(textureLod(plane, (p+vec2(-3,-3))*stride, 0.).r,
             textureLod(plane, (p+vec2(5,-2))*stride, 0.).r,
             textureLod(plane, (p+vec2(-7,0))*stride, 0.).r,
             textureLod(plane, (p+vec2(0,7))*stride, 0.).r));
}

// A weak pattern can still have a clear displacement. Scale the
// match cost by local contrast. Bound the gain so that decoder
// noise alone remains weak evidence.
float patchWeight(Patch current) {
    vec4 hi = max(current.a,current.b), lo = min(current.a,current.b);
    float contrast = max(max(hi.x,hi.y),max(hi.z,hi.w)) -
                     min(min(lo.x,lo.y),min(lo.z,lo.w));
    return clamp(.12/max(contrast,.001),1.,4.);
}

float matchCost(Patch current, vec2 p) {
    Patch previous = samplePatch(history[0],p);
    return patchWeight(current) * dot(abs(current.a-previous.a)+abs(current.b-previous.b),
                                      vec4(255./(8.*219.)));
}

#ifndef RESOLVE
// One group searches a tile. Every lane sees the same prior and
// patch. Only the candidate probes are partitioned. Merge before
// branching on cost, with earlier probes winning ties.
layout(local_size_x = 16) in;
layout(rgba16f, binding=5) writeonly uniform image2D searchGrid;
const int lanes = int(gl_WorkGroupSize.x);
shared vec4 candidates[lanes];
// A negative rank preserves the winner of the preceding round on a tie.
int rank = -1;
void mergeSearch(inout vec2 best, inout float cost) {
    candidates[gl_LocalInvocationIndex] = vec4(best,cost,rank);
    barrier();
    for (int i=0; i<lanes; ++i) {
        vec4 v = candidates[i];
        if (v.z<cost || (v.z==cost && int(v.w)<rank)) {
            best = v.xy;
            cost = v.z;
            rank = int(v.w);
        }
    }
    barrier();
    rank = -1;
}

void consider(Patch current, vec2 p, vec2 d, inout vec2 best, inout float cost, int priority) {
    float score = matchCost(current,p+d) + .0001*dot(abs(d),vec2(1));
    if (score<cost) {
        best = d;
        cost = score;
        rank = priority;
    }
}

void firstSearch(ivec2 tile, vec2 center, Patch current, inout vec2 best, inout float cost) {
    // Short steps first. Neighboring tiles cover different offsets
    // of the wider search before the second pass compares their matches.
    int lane = int(gl_LocalInvocationIndex);
    for (int k=lane; k<25; k+=lanes)
        if (k!=12) consider(current,center,ivec2(k%5,k/5)-2,best,cost,k);
    mergeSearch(best,cost);
    if (cost>.027) {
        for (int k=lane; k<100; k+=lanes) {
            ivec2 d = -46+3*tile%10+10*ivec2(k%10,k/10);
            if (all(lessThanEqual(d,ivec2(46))))
                consider(current,center,d,best,cost,k);
        }
        mergeSearch(best,cost);
    }
}

void trackedSearch(ivec2 tile, vec2 center, Patch current, inout vec2 best, inout float cost) {
    // Stagger shallow slopes and their transposes between tiles.
    int lane = int(gl_LocalInvocationIndex);
    for (int k=lane; k<12; k+=lanes) {
        vec2 d = vec2(18+2*(tile.x%2)+4*(k/4),tile.y%2==0 ? 3. : -3.);
        if (k%4>=2) d = d.yx;
        consider(current,center,k%2==0 ? d : -d,best,cost,k);
    }
    // Every tile tries short diagonals. A 2 x 2 group covers
    // the rest of the four-pixel grid out to 24 source pixels.
    for (int k=lane; k<25; k+=lanes) {
        ivec2 d = ivec2(k%5,k/5)-2;
        if (d.x!=0 && d.y!=0)
            consider(current,center,4*d,best,cost,12+k);
    }
    for (int k=lane; k<49; k+=lanes) {
        ivec2 d = -6+tile%2+2*ivec2(k%7,k/7);
        if (d.x!=0 && d.y!=0 && d.x<=6 && d.y<=6 && max(abs(d.x),abs(d.y))>2)
            consider(current,center,4*d,best,cost,37+k);
    }
    mergeSearch(best,cost);
}


// Consecutive searches can span several originals. The vector d
// measures the earlier pair. fieldSpan.y counts current pair durations.
// Compare both velocities only when they make distinct predictions.
bool stepMotion(ivec2 tile, vec2 d, float ratio, float fixedCost,
                float scaledCost, bool locked) {
    if (fieldSpan.x<=1.) return locked;
    bool different = length(d*(ratio-1.))>.025;
    bool repeated = different && fixedCost<min(.004,scaledCost*.5);

    // If the current pair also fits d, test for a change of speed during
    // the gap. Otherwise project d using the interval that produced it.
    // When the two paths coincide, only the pair can separate them.
    float periods = fieldSpan.y;
    if (different && (!repeated || length(d*(fieldSpan.x-periods))<.40))
        periods *= ratio;
    if (length(d*(fieldSpan.x-periods))<.40) return locked || repeated;
    vec2 size = MotionSize();
    vec2 offset = d*fieldSpan.x;
    ivec2 last = textureSize(field,0)-1;
    ivec2 from = clamp(tile+ivec2(round(offset/tileSize())),ivec2(0),last);
    float fixedVotes = 0., timedVotes = 0.;
    for (int j=-1; j<=1; ++j)
    for (int i=-1; i<=1; ++i) {
        ivec2 t = from+ivec2(i,j);
        if (any(lessThan(t,ivec2(0))) || any(greaterThan(t,last))) continue;
        vec4 prior = texelFetch(field,t,0);
        if (abs(prior.w)<1. || prior.z>.035 || length(prior.xy-d)>.70) continue;
        vec2 center = tileCenter(t);
        vec2 fixedPos = center-offset;
        vec2 timedPos = center-d*periods;
        if (any(lessThan(min(fixedPos,timedPos),vec2(1.))) ||
            any(greaterThan(max(fixedPos,timedPos),size-1.))) continue;
        float saved = abs(prior.w)-1.;
        float a = abs(saved-pathSignal(fixedPos));
        float b = abs(saved-pathSignal(timedPos));
        fixedVotes += float(a<.023 && a*1.7+.005<b);
        timedVotes += float(b<.023 && b*1.7+.005<a);
    }
    // A new lock requires two independent matches and a clear majority.
    return locked ? fixedVotes>timedVotes : fixedVotes>=2. && fixedVotes>2.*timedVotes;
}

vec4 estimateMotion(ivec2 tile) {
    int lane = int(gl_LocalInvocationIndex);
    vec2 center = tileCenter(tile);
    Patch current = samplePatch(planes[0], center);
    float base = matchCost(current, center);
    // Compare equal travel with the time-scaled motion of the same real
    // pair. Identical intervals alone cannot establish a fixed step.
    vec4 prior = texelFetch(field,tile,0);
    // After a longer bypass, only a close match on this pair can
    // spare the full first search.
    bool recheck = fieldUse==Recheck;
    if (intervalRatio>0. && prior.z<(recheck ? .025 : .04) &&
        prior.xy!=vec2(0.) && base>=.006) {
        vec2 scaled = prior.xy*intervalRatio;
        bool valid = intervalRatio>=.125 && intervalRatio<=8.;
        bool within = valid && all(lessThanEqual(abs(scaled),vec2(47.)));
        bool locked = prior.w<0.;
        // Even a quarter-pixel separation can be significant on a slow pan.
        bool separate = length(scaled-prior.xy)>.25;
        float fixedCost = matchCost(current,center+prior.xy);
        float scaledCost = within ? matchCost(current,center+scaled) : 1.;
        // Keep a confirmed step across short gaps only while this pair
        // agrees. A longer gap needs a close local match as well.
        if (fieldSpan.x>1. && fixedCost<min(.019,base*.5))
            locked = stepMotion(tile,prior.xy,within ? intervalRatio : 1.,fixedCost,
                                scaledCost,locked && (!recheck || fixedCost<.004));
        if (recheck && locked && fixedCost<min(.019,base*.5))
            return vec4(prior.xy,fixedCost,0.);

        // A turn can miss the coarse probes. Validate a reversed
        // step only when the two hypotheses predict different travel.
        if (locked && valid && separate) {
            float reverseCost = matchCost(current,center-prior.xy);
            if (reverseCost<min(.004,base*.5))
                return vec4(-prior.xy,reverseCost,0.);
        }
        if (!recheck && valid) {
            if ((locked || (fieldUse==Adjacent && separate)) &&
                fixedCost<min(.03,base*.6) &&
                (fixedCost<.004 || fixedCost+.004<scaledCost ||
                 (locked && fixedCost<scaledCost+.004))) {
                return vec4(prior.xy,fixedCost,0.);
            }
            if (scaledCost<min(.02,base*.5))
                return vec4(scaled,scaledCost,base);
        }
        if (within) {
            float reverseCost = matchCost(current,center-scaled);
            if (reverseCost<min(.012,base*.5))
                return vec4(-scaled,reverseCost,base);
        }
    }
    float cost = base;
    vec2 best = vec2(0);
    if (base >= .006) {
        // Axis-aligned pans can finish without a two-dimensional search.
        for (int n=4; n<=16 && cost>.003; n+=4) {
            const ivec2 axis[4] = ivec2[4](ivec2(1,0),ivec2(-1,0),ivec2(0,1),ivec2(0,-1));
            if (lane<4)
                consider(current,center,n*axis[lane],best,cost,lane);
            mergeSearch(best,cost);
        }
        if (cost>.012) {
            // Reopen the sparse search if a turn invalidates a recent
            // hint. A prediction (negative ratio) reuses the same pair.
            if (intervalRatio>=0. && fieldUse!=Adjacent)
                firstSearch(tile,center,current,best,cost);
            else
                trackedSearch(tile,center,current,best,cost);
        }
        for (int n=2; n>0 && cost>.003; n/=2) {
            vec2 origin = best;
            for (int k=lane; k<9; k+=lanes) {
                if (k!=4) consider(current,center,origin+n*(ivec2(k%3,k/3)-1),best,cost,k);
            }
            mergeSearch(best,cost);
        }
    }
    // A projection has no temporal hint. If local refinement still
    // failed, let each tile sample a different part of a wider search.
    // A 7x7 neighborhood covers displacements out to 55 pixels in steps
    // of two. Refine only a new winner, preserving good short matches.
    if (wideProjection() && cost>.027) {
        float before = cost;
        for (int k=lane; k<64; k+=lanes) {
            ivec2 d = -55 + 2*(tile%7) + 14*ivec2(k%8,k/8);
            if (max(abs(d.x),abs(d.y))>23)
                consider(current,center,d,best,cost,k);
        }
        mergeSearch(best,cost);
        if (cost<before) {
            vec2 origin = best;
            if (lane<9 && lane!=4)
                consider(current,center,origin+ivec2(lane%3,lane/3)-1,best,cost,lane);
            mergeSearch(best,cost);
        }
    }
    // Refine a non-integral shift only if the joint fit improves the match.
    if (best!=vec2(0) && cost>.005 && cost<.04 && cost<.75*base) {
        vec2 p = center+best;
        float mid = matchCost(current,p);
        vec2 left = vec2(matchCost(current,p-vec2(.5,0)),matchCost(current,p-vec2(0,.5)));
        vec2 right = vec2(matchCost(current,p+vec2(.5,0)),matchCost(current,p+vec2(0,.5)));
        vec2 offset = clamp(.25*(left-right)/max(left+right-2.*mid,vec2(.003)),vec2(-.5),vec2(.5));
        float score = matchCost(current,p+offset);
        if (score+.0007<mid) {
            best += offset;
            cost = score;
        }
    }
    return vec4(best,cost,base);
}

void main() {
    ivec2 tile = ivec2(gl_WorkGroupID.xy);
    vec4 result = estimateMotion(tile);
    if (gl_LocalInvocationIndex==0u) imageStore(searchGrid,tile,result);
}
#else
layout(binding=4) uniform sampler2D candidates;

vec4 saveMotion(vec4 motion, vec2 center) {
    if (motion.xy!=vec2(0.)) {
        float sampleY = pathSignal(center);
        motion.w = (motion.w>0. ? 1. : -1.)*(1.+sampleY);
    }
    return motion;
}

void main() {
    ivec2 tile = ivec2(gl_FragCoord.xy);
    ivec2 limit = textureSize(candidates,0);
    vec4 local = texelFetch(candidates,tile,0);
    vec2 center = tileCenter(tile);
    Patch current = samplePatch(planes[0],center);
    vec2 winner = vec2(0.);
    float support = 0., fixedSteps = 0.;
    if (fieldUse==Recheck && local.w==0.) {
        color = saveMotion(local,center);
        return;
    }
    bool uncertain = intervalRatio>0. && local.z>.018 && local.w>.012;
    bool wide = fieldUse==Recheck || uncertain;
    if (wide && intervalRatio>0.) {
        // Sparse search chooses a single match and loses the distinction
        // between fixed steps and timed motion. When the neighbors already
        // measured a fixed step, use ordinary consensus to verify it.
        int repeated = 0;
        for (int j=-1; j<=1; ++j)
        for (int i=-1; i<=1; ++i) {
            ivec2 t = tile+ivec2(i,j);
            if (any(lessThan(t,ivec2(0))) || any(greaterThanEqual(t,limit))) continue;
            vec4 v = texelFetch(candidates,t,0);
            if (v.xy!=vec2(0.) && v.w==0. && v.z<.019) repeated++;
        }
        if (repeated>=3) wide = false;
    }
    if (intervalRatio==0. || wide) {
        // Each tile tried a different part of the grid. Test those
        // observations here before trusting the least costly one.
        float error = local.w;
        for (int y=-3; y<=3; ++y)
        for (int x=-3; x<=3; ++x) {
            ivec2 t = clamp(tile+ivec2(x,y),ivec2(0),limit-1);
            vec4 v = texelFetch(candidates,t,0);
            float localCost = matchCost(current,center+v.xy)+v.z*.3;
            if (v.xy!=vec2(0.) && v.z<.047 && localCost<error) {
                error = localCost;
                winner = v.xy;
                support = 1.;
            }
        }
    } else {
        vec4 votes[9];
        int k = 0;
        for (int j=-1; j<=1; ++j)
        for (int i=-1; i<=1; ++i) {
            ivec2 t = tile+ivec2(i,j);
            if (any(lessThan(t,ivec2(0))) || any(greaterThanEqual(t,limit))) {
                votes[k++] = vec4(0);
                continue;
            }
            vec4 v = texelFetch(candidates,t,0);
            float weight = clamp(1.25-30.*v.z,0.,1.);
            if (v.xy==vec2(0.) || (v.w>0. && v.z+.001>=v.w*.8)) weight = 0.;
            votes[k++] = vec4(v.xy,weight,float(v.w==0.));
        }
        // Choose one observed displacement to avoid blending objects.
        for (int i=0; i<9; ++i) {
            if (votes[i].z==0.) continue;
            float sum = 0., repeated = 0.;
            for (int j=0; j<9; ++j) {
                vec2 d = votes[i].xy-votes[j].xy;
                float w = votes[j].z*max(0.,1.-.5*dot(d,d));
                sum += w;
                repeated += w*votes[j].w;
            }
            sum += .12*votes[i].z;
            if (sum>support) {
                support = sum;
                winner = votes[i].xy;
                fixedSteps = repeated;
            }
        }
    }
    // Keep the ordinary consensus unless a distant motion candidate
    // fits this tile considerably better. Recheck against the actual
    // pixels here, since a nearby tile can belong to a different object.
    if (wideProjection() && local.z>.018 && support<2.5) {
        float error = min(local.z,matchCost(current,center+winner));
        for (int y=-3; y<=3; ++y)
        for (int x=-3; x<=3; ++x) {
            vec4 v = texelFetch(candidates,clamp(tile+ivec2(x,y),ivec2(0),limit-1),0);
            if (max(abs(v.x),abs(v.y))<23. || v.z>.030) continue;
            float score = matchCost(current,center+v.xy)+.3*v.z;
            if (score<error) {
                error = score;
                winner = v.xy;
                support = 1.;
            }
        }
    }
    // Verify the chosen vector on this tile. Keep a better local
    // vector for a moving object on a differently scrolling background.
    float cost = matchCost(current,center+winner);
    bool preferLocal = local.xy!=vec2(0.) && local.z<.012 && cost>local.z+.007;
    if (!preferLocal && winner!=vec2(0.) && (cost<.005 ||
        (cost<.05 && cost<.8*local.w) || (support>2.5 && cost<.10))) {
        color = vec4(winner,cost,float(2.*fixedSteps<support));
    } else if (preferLocal || (local.z<.023 && local.z+.002<local.w*.62) || local.w==0.) {
        color = vec4(local.xyz,float(local.w!=0.));
    } else {
        color = vec4(0.,0.,1.,0.);
    }
    // An isolated vector at a cut can fit one patch by chance.
    // Check a second patch before displacing the tile.
    if (support<1.5 && color.w>0. && color.xy!=vec2(0.) && color.z>.008) {
        vec2 extra = center+vec2(4.,-5.);
        if (matchCost(samplePatch(planes[0],extra),extra+color.xy)>.065)
            color = vec4(0.,0.,1.,0.);
    }
    color = saveMotion(color,center);
}
#endif
