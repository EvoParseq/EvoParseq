pub(super) const SOURCE: &str = r#"
// NVENC Main 4:2:0, one independent slice per CTU row.
// Width and visible height come from the bounded diagnostic envelope.
// The SPS must agree before the first CABAC bin can be decoded.
uint wide(){return stream[3];}
uint highY(){return (stream[4]+31)&~31u;}
uint columns(){return wide()/32;}
uint slices(){return highY()/32;}
uint maxBlocks(){return columns()*96;}
// Stream-level profile, not remotely negotiable. The entropy reader
// validates it against the actual PPS, SPS and first slice of each row.
uint ctuCount(){return columns()*slices();}
uint descBase(){return 256+3*ctuCount();}
uint blockIndex(uint r,uint b){return descBase()+maxBlocks()*r+b;}
uint metaBase(){return descBase()+96*ctuCount();}
uint edgeBase(){return metaBase()+96*ctuCount();}
// NVENC profile: even asymmetric prediction units start and end on
// the 8x8 grid. Keep four independent 4x4 deblock fields per motion cell.
uint edgeAt(uint x,uint y){return edgeBase()+(y/8)*(wide()/8)+x/8;}
uint edgeShift(uint x,uint y){return ((x&4)+2*(y&4))*3/4;}
uint edgeFlags(uint x,uint y){
    uint v=uint(jobs[edgeAt(x,y)]);
    return ((v>>edgeShift(x,y))&7)|((v>>12)<<3);
}
void markEdge(uint x,uint y,uint flag){
    jobs[edgeAt(x,y)]|=int(flag<<edgeShift(x,y));
}
uint unpackQ(uint row){return uint(jobs[208+row]);}
// jobs: 40 slots each for slice offsets, counts, status and TU counts,
// then SPS, PPS and error counters. Each CTU can describe 96 4x4 blocks.
bool predictive(){return stream[2]!=0;}
[numthreads(128,1,1)]
void movieIndex(uint3 tid:SV_DispatchThreadID){
    baseWord=5;lengthBytes=stream[0];failed=0;
    uint j=tid.x;
    if(j+8>=lengthBytes)return;
    if(octet(j)!=0 || octet(j+1)!=0 || octet(j+2)!=1)return;
    uint typeByte=octet(j+3);
    if(octet(j+4)!=1){InterlockedAdd(jobs[162],1);return;}
    uint a=j+5;
    if(typeByte==(predictive()?2:38)){
        start(a);
        uint first=bitIn();
        if(!predictive())bitIn();
        if(ue()!=0){InterlockedAdd(jobs[162],1);return;}
        uint address=0;
        if(first==0)address=take(firstbithigh(columns()*slices()-1)+1);
        uint r=address/columns();
        if(r>=slices() || address!=r*columns() || (r==0)!=(first==1)){InterlockedAdd(jobs[162],1);return;}
        if(ue()!=(predictive()?1:2)){InterlockedAdd(jobs[162],1);return;}
        if(predictive()){
            if(take(8)!=(stream[2]&255)){InterlockedAdd(jobs[162],1);return;}
            // One short-term SPS reference, SAO, no list or CABAC override.
            if(take(6)!=57){InterlockedAdd(jobs[162],1);return;}
        }else if(take(2)!=3){InterlockedAdd(jobs[162],1);return;}
        int q=26+se();
        // The negotiated fixed-QP profile stays below the nonlinear 4:2:0 chroma table.
        if(q<0 || q>29){InterlockedAdd(jobs[162],1);return;}
        InterlockedAdd(jobs[168+r],int(j));
        InterlockedAdd(jobs[208+r],q);
        if(take(2)!=3){InterlockedAdd(jobs[162],1);return;}
        if(take(bitsLeft)!=0 || failed!=0){InterlockedAdd(jobs[162],1);return;}
        InterlockedAdd(jobs[r],int(cursor));
        InterlockedAdd(jobs[40+r],1);
    }else if(typeByte==66){
        // Fixed profile through the coding-tool flags. VUI is not consumed.
        start(a);
        if(take(8)!=1){InterlockedAdd(jobs[162],1);return;}
        take(32);take(32);take(32);
        if(ue()!=0){InterlockedAdd(jobs[162],1);return;}
        if(ue()!=1){InterlockedAdd(jobs[162],1);return;}
        if(ue()!=wide()){InterlockedAdd(jobs[162],1);return;}
        if(ue()!=highY()){InterlockedAdd(jobs[162],1);return;}
        uint crop=0;
        if(bitIn()!=0){
            [loop]for(uint side=0;side<3;side++){
                if(ue()!=0){InterlockedAdd(jobs[162],1);return;}
            }
            crop=2*ue();
        }
        if(crop!=highY()-stream[4]){InterlockedAdd(jobs[162],1);return;}
        if(take(2)!=3){InterlockedAdd(jobs[162],1);return;}
        if(ue()!=4){InterlockedAdd(jobs[162],1);return;}
        bitIn();ue();ue();ue();
        if(take(6)!=18){InterlockedAdd(jobs[162],1);return;}
        if(ue()!=0){InterlockedAdd(jobs[162],1);return;}
        if(ue()!=3){InterlockedAdd(jobs[162],1);return;}
        if(ue()!=3){InterlockedAdd(jobs[162],1);return;}
        if(ue()!=3){InterlockedAdd(jobs[162],1);return;}
        if(take(4)!=6){InterlockedAdd(jobs[162],1);return;}
        if(ue()!=1){InterlockedAdd(jobs[162],1);return;}
        if(ue()!=1){InterlockedAdd(jobs[162],1);return;}
        if(ue()!=0){InterlockedAdd(jobs[162],1);return;}
        uint flags=take(5);
        if(flags!=24 || failed!=0){InterlockedAdd(jobs[162],1);return;}
        InterlockedAdd(jobs[160],1);
    }else if(typeByte==68){
        start(a);
        if(take(32)!=0xc0f7c0ccu){InterlockedAdd(jobs[162],1);return;}
        if(take(8)!=0x90 || failed!=0){InterlockedAdd(jobs[162],1);return;}
        InterlockedAdd(jobs[161],1);
    }else if(typeByte<64)InterlockedAdd(jobs[162],1);
}

static uint rowId,blockCount;
// One bounded pair of lists per independent slice. No atomics per TU.
static uint codedCount;
RWBuffer<uint> workSize:register(u5);
uint chunkBase(){return edgeBase()+32*ctuCount();}
cbuffer WorkLimits:register(b0){uint4 limits;}
// Index counters and edge tags are the only jobs read before assignment.
// Descriptors, SAO parameters and vectors are overwritten by the producer.
[numthreads(128,1,1)]
void resetFrame(uint3 id:SV_DispatchThreadID){
    if(id.x<256)jobs[id.x]=0;
    if(id.x<16*ctuCount())jobs[edgeBase()+id.x]=0;
    if(id.x<4)workSize[id.x]=0;
}
static const uint zig[85]={
    0,0,8,1,9,0,8,1,16,9,2,24,17,10,3,25,18,
    11,26,19,27,0,8,1,16,9,2,24,17,10,3,32,25,18,
    11,4,40,33,26,19,12,5,48,41,34,27,20,13,6,56,49,
    42,35,28,21,14,7,57,50,43,36,29,22,15,58,51,44,37,
    30,23,59,52,45,38,31,60,53,46,39,61,54,47,62,55,63
};
uint2 scanCoord(uint rank,uint side,uint order){
    if(order==1)return uint2(rank%side,rank/side);
    if(order==2)return uint2(rank/side,rank%side);
    uint v=zig[(side*side-1)/3+rank];
    return uint2(v&7,v>>3);
}
uint sampleOffset(uint x,uint y,uint c){
    return c==0?y*wide()+x:wide()*highY()+(c-1)*(wide()*highY()/4)+y*(wide()/2)+x;
}
// A reconstructed Main sample occupies only the low byte. Pending signed
// coefficients and residuals occupy the upper half instead, so a previously
// reconstructed surface already contains a zero residual at every pixel.
// Both ping-pong destinations are initialized at each IDR boundary.
int residualAt(uint index){return int(picture[index])>>16;}
void tagEdges(uint x,uint y,uint logN){
    uint n=1u<<logN;
    [loop]for(uint i=0;i<n;i+=4){
        markEdge(x,y+i,1);
        markEdge(x+i,y,2);
    }
}
// An independent slice spans one CTU row. A zero tag indicates an
// unavailable neighbour (including intra). The cleared map also
// excludes future partitions. Skip flags are separate from vectors.
uint vectorAt(uint x,uint y){return edgeAt(x,y)+16*ctuCount();}
uint tagAt(int x,int y){
    if(x<0 || x>=int(wide()) || (y>>5)!=int(rowId))return 0;
    return uint(jobs[edgeAt(x,y)])>>12;
}
int2 unpackVector(uint v){return int2(int(v<<16)>>16,int(v)>>16);}
uint packVector(int2 mv){return (uint(mv.x)&65535u)|(uint(mv.y)<<16);}
uint candidate(int x,int y){
    if(tagAt(x,y)==0)return 0x80008000u;
    return uint(jobs[vectorAt(x,y)]);
}
uint spatialVector(int x,int y,int w,int h,uint idx,bool mergeMode,uint excluded){
    const uint none=0x80008000u;
    uint a1=candidate(x-1,y+h-1),a0=candidate(x-1,y+h);
    uint b1=candidate(x+w-1,y-1),b0=candidate(x+w,y-1);
    if(!mergeMode){
        // Single L0 reference. Select A0/A1 then B0/B1/B2 for AMVP.
        uint a=a0!=none?a0:a1;
        uint b=b0!=none?b0:b1;
        if(b==none)b=candidate(x-1,y-1);
        if(a!=none){
            if(idx==0)return a;
            idx--;
        }
        if(b!=none && b!=a && idx==0)return b;
        return 0;
    }
    uint count=0;
    if(a1!=none && excluded!=2){if(count==idx)return a1;count++;}
    if(b1!=none && excluded!=1 && (excluded==2 || b1!=a1)){if(count==idx)return b1;count++;}
    if(b0!=none && (excluded==1 || b0!=b1)){if(count==idx)return b0;count++;}
    if(a0!=none && (excluded==2 || a0!=a1)){if(count==idx)return a0;count++;}
    if(count==idx && count<4){
        uint corner=candidate(x-1,y-1);
        if(corner!=none && (excluded==2 || corner!=a1) && (excluded==1 || corner!=b1))return corner;
    }
    return 0;
}
void scheduleRow(uint code){
    if(rowId==0){workSize[0]=64;workSize[2]=1;}
    if(code==0){
        // One allocation per active row. At most 90 chunks per 1080p slice.
        if(codedCount!=0){
            uint chunks=(codedCount+63)>>6;
            uint firstChunk;
            InterlockedAdd(workSize[1],chunks,firstChunk);
            [loop]for(uint j=0;j<chunks;j++)
                jobs[chunkBase()+firstChunk+j]=int((rowId<<16)|(j<<6));
        }
        InterlockedMax(workSize[3],blockCount);
    }
    jobs[80+rowId]=int(code);
    jobs[120+rowId]=int(blockCount|(codedCount<<16));
}
RWStructuredBuffer<uint> priorFrame : register(u3);
// H.265 8.5.3. Eight-tap quarter luma and four-tap eighth chroma.
// Keep both axes at full precision until the final rounding step.
static const int lumaFilter[32]={
    0,0,0,64,0,0,0,0, -1,4,-10,58,17,-5,1,0,
    -1,4,-11,40,40,-11,4,-1, 0,1,-5,17,58,-10,4,-1
};
static const int chromaFilter[32]={
    0,64,0,0, -2,58,10,-2, -4,54,16,-2, -6,46,28,-4,
    -4,36,36,-4, -4,28,46,-6, -2,16,54,-4, -2,10,58,-2
};
int tap(uint c,uint phase,uint i){
    return c==0?lumaFilter[8*phase+i]:chromaFilter[4*phase+i];
}
// One prediction cell shares its vector across 8x8 Y and two 4x4 chroma tiles.
// The filter halo is 15x15 for Y and 7x7 for each chroma plane.
groupshared int refTile[323];
groupshared int horizontalTap[176];
void reconstructMotion(uint index,int pred){
    picture[index]=uint(clamp(pred+residualAt(index),0,255));
}
[numthreads(8,8,1)]
void movieMotion(uint3 gid:SV_GroupID,uint lane:SV_GroupIndex){
    uint2 base=gid.xy*8;
    bool activeCell=jobs[80+(base.y>>5)]==0 && jobs[edgeAt(base.x,base.y)]>=4096;
    int2 mv=unpackVector(uint(jobs[vectorAt(base.x,base.y)]));
    [unroll]for(uint c=0;c<3;c++){
        uint shift=uint(c!=0),bits=2+shift;
        uint n=8>>shift, stride=2*n-1;
        uint2 pos=base>>shift;
        uint2 phase=uint2(mv)&((1u<<bits)-1);
        int2 origin=int2(pos)+(mv>>bits);
        int2 limit=int2(wide()>>shift,highY()>>shift)-1;
        uint tile=c==0?0:(c==1?225:274);
        uint partial=c==0?0:(c==1?120:148);
        bool useTaps=activeCell && (phase.x|phase.y)!=0;
        if(useTaps){
            int bias=int(n/2)-1;
            [loop]for(uint j=lane;j<stride*stride;j+=64){
                int2 src=clamp(origin+int2(j%stride,j/stride)-bias,0,limit);
                refTile[tile+j]=int(priorFrame[sampleOffset(src.x,src.y,c)]);
            }
        }
        GroupMemoryBarrierWithGroupSync();
        if(useTaps){
            [loop]for(uint t=lane;t<n*stride;t+=64){
                uint addr=tile+(t/n)*stride+t%n;
                int sum=0;
                [loop]for(uint k=0;k<n;k++)sum+=refTile[addr+k]*tap(c,phase.x,k);
                horizontalTap[partial+t]=sum;
            }
        }
        GroupMemoryBarrierWithGroupSync();
        if(activeCell && lane<n*n){
            uint2 xy=uint2(lane%n,lane/n);
            uint index=sampleOffset(pos.x+xy.x,pos.y+xy.y,c);
            int pred;
            if(useTaps){
                int acc=0;
                [loop]for(uint i=0;i<n;i++)acc+=horizontalTap[partial+lane+i*n]*tap(c,phase.y,i);
                pred=clamp((acc+2048)>>12,0,255);
            }else if(all(mv==0)){
                pred=int(priorFrame[index]);
            }else{
                int2 src=clamp(origin+int2(xy),0,limit);
                pred=int(priorFrame[sampleOffset(src.x,src.y,c)]);
            }
            reconstructMotion(index,pred);
        }
    }
}
// The row is an independent slice. Samples from a later transform
// block in Z order are unavailable even if they are in the same row.
uint spread(uint v){return (v&1)|((v&2)<<1)|((v&4)<<2);}
uint zOrder(uint x,uint y,uint c){
    uint scale=uint(c!=0);
    uint bx=x<<scale,by=y<<scale;
    return (bx>>5)*64+spread(bx>>2)+2*spread(by>>2);
}
groupshared int edgeData[129];
int neighbor(int k){return edgeData[64+k];}
int refValue(int k,uint n,bool smoothRef){
    int v=neighbor(k);
    if(!smoothRef || abs(k)==int(2*n))return v;
    return (neighbor(k-1)+2*v+neighbor(k+1)+2)>>2;
}
static const int slopes[9]={0,2,5,9,13,17,21,26,32};
static const int inverseSlope[9]={0,4096,1638,910,630,482,390,315,256};
int projection(int k,int axis,int inv){
    return k>=0?axis*k:-axis*((128-k*inv)>>8);
}
int predictSample(uint mode,int i,int j,int n,uint L,uint c,int dc){
    if(mode==1){
        if(c==0 && n<32){
            if(i==0 && j==0)return (neighbor(-1)+neighbor(1)+2*dc+2)>>2;
            if(i==0)return (neighbor(-j-1)+3*dc+2)>>2;
            if(j==0)return (neighbor(i+1)+3*dc+2)>>2;
        }
        return dc;
    }
    int dist=min(abs(int(mode)-10),abs(int(mode)-26));
    bool filtered=c==0 && n>4 && dist>(n==8?7:(n==16?1:0));
    if(mode==0){
        int h=(n-1-i)*refValue(-1-j,n,filtered)+(1+i)*refValue(n+1,n,filtered);
        int v=(n-1-j)*refValue(1+i,n,filtered)+(1+j)*refValue(-n-1,n,filtered);
        return (h+v+n)>>(L+1);
    }
    bool vert=mode>=18;
    int axis=vert?1:-1;
    int direction=vert?int(mode)-26:10-int(mode);
    int a=abs(direction);
    int u=vert?i:j,v=vert?j:i;
    int delta=(v+1)*slopes[a]*(direction<0?-1:1);
    int k=u+1+(delta>>5),frac=delta&31;
    int p=refValue(projection(k,axis,inverseSlope[a]),n,filtered);
    if(frac!=0){
        int next=refValue(projection(k+1,axis,inverseSlope[a]),n,filtered);
        p=((32-frac)*p+frac*next+16)>>5;
    }
    if(a==0 && c==0 && n<32 && u==0){
        p=clamp(p+((neighbor(-axis*(v+1))-neighbor(0))>>1),0,255);
    }
    return p;
}
[numthreads(64,1,1)]
void moviePredict(uint3 groupId:SV_GroupID,uint lane:SV_GroupIndex){
    uint row=groupId.x;
    uint count=jobs[80+row]==0?min(maxBlocks(),uint(jobs[120+row])&65535u):0;
    // A constant-buffer bound keeps all lanes at the same barriers.
    [loop]for(uint block=0;block<limits.w;block++){
        bool validBlock=block<count;
        uint d=validBlock?uint(jobs[blockIndex(row,min(block,maxBlocks()-1))]):0;
        uint x=d&2047,y=(d>>11)&2047,mode=(d>>22)&63,L=2+((d>>28)&3),c=d>>30;
        // Inter samples have already been reconstructed by movieMotion.
        validBlock=validBlock && mode!=35;
        uint n=1u<<L;
        // Slice origins are known from dispatch, including chroma rows.
        // Never substitute grey at an internal CU or transform boundary.
        uint shift=c==0?0u:1u;
        uint firstY=(row*32u)>>shift;
        uint endY=((row+1u)*32u)>>shift;
        uint startZ=zOrder(x,y,c);
        uint availTop=n,availLeft=n;
        if(x+n<(wide()>>shift) && zOrder(x+n,y-1,c)<startZ)availTop=2*n;
        if(y+n<endY && zOrder(x-1,y+n,c)<startZ)availLeft=2*n;
        if(validBlock && lane<2*n){
            uint lastX=x-uint(x>0u);
            uint lastY=y-uint(y>firstY);
            uint topX=x+min(lane,availTop-1u);
            uint leftY=y+min(lane,availLeft-1u);
            // Edge substitution uses the nearest available sample.
            uint a=sampleOffset(y>firstY?topX:lastX,lastY,c);
            uint b=sampleOffset(lastX,x>0u?leftY:lastY,c);
            bool origin=x==0u && y==firstY;
            edgeData[65+lane]=origin?128:int(picture[a]);
            edgeData[63-lane]=origin?128:int(picture[b]);
            if(lane==0)edgeData[64]=origin?128:int(picture[sampleOffset(lastX,lastY,c)]);
        }
        GroupMemoryBarrierWithGroupSync();
        // Uniform shared-memory reads let each lane form the same DC
        // value once without a separate group barrier on every block.
        int dc=0;
        if(validBlock && mode==1){
            int sum=int(n);
            [loop]for(uint r=1;r<=n;r++)sum+=edgeData[64+r]+edgeData[64-r];
            dc=sum>>(L+1);
        }
        [loop]for(uint t=lane;t<(validBlock?n*n:0);t+=64){
            uint dx=t&(n-1),dy=t>>L;
            uint loc=sampleOffset(x+dx,y+dy,c);
            int sampleYuv=predictSample(mode,int(dx),int(dy),int(n),L,c,dc);
            picture[loc]=uint(clamp(sampleYuv+residualAt(loc),0,255));
        }
        AllMemoryBarrierWithGroupSync();
    }
}
// Adler-32 with zero seed as used by framecrc. Reduce weighted
// contributions on device. No frame or digest leaves the GPU.
groupshared uint2 sums[128];
[numthreads(128,1,1)]
void movieCheck(uint lane:SV_GroupIndex){
    uint2 sum=0;
    uint ySize=wide()*stream[4];
    uint total=ySize+ySize/2;
    uint pad=wide()*(highY()-stream[4]);
    [loop]for(uint j=lane;j<total;j+=128){
        uint v=picture[j+(j<ySize?0:(j<ySize+ySize/4?pad:pad+pad/4))];
        sum+=uint2(v,((total-j)*v)%65521);
    }
    sums[lane]=sum%65521;
    GroupMemoryBarrierWithGroupSync();
    [unroll]for(uint step=64;step>0;step>>=1){
        if(lane<step)sums[lane]+=sums[lane+step];
        GroupMemoryBarrierWithGroupSync();
    }
    if(lane==0){
        uint2 check=sums[0]%65521;
        uint code=0;
        [loop]for(uint row=0;row<slices();row++)if(jobs[row+80]!=0)code=uint(jobs[row+80]);
        if(code==0 && (check.x|(check.y<<16))!=stream[1])code=95;
        report[stream[2]]=0x80000000u|code;
    }
}

// Separable HEVC integer transforms. The vertical result is confined to
// this group. The second pass writes the residual back into its own slot.
groupshared int verticalStage[1024];
groupshared int dequantized[1024];
static const int basis[33]={90,90,90,90,89,88,87,85,83,82,80,78,75,73,70,67,64,61,57,54,50,46,43,38,36,31,25,22,18,13,9,4,0};
static const int dst4[16]={29,55,74,84,74,74,0,-74,84,-29,-74,55,55,-84,74,-29};
int weight(uint k,uint pos,uint L,bool sine){
    if(sine)return dst4[4*k+pos];
    if(k==0)return 64;
    uint a=(k*(2*pos+1)<<(5-L))&127;
    if(a>64)a=128-a;
    return a>32?-basis[64-a]:basis[a];
}
[numthreads(64,1,1)]
void movieInverse(uint3 id:SV_GroupID,uint lane:SV_GroupIndex){
    uint r=id.y,i=id.x;
    uint chunk=uint(jobs[chunkBase()+id.y]);
    r=chunk>>16;
    i+=(chunk&65535);
    // Padding does not participate, but every lane reaches both barriers.
    bool coded=jobs[80+r]==0 && i<(uint(jobs[120+r])>>16);
    uint d=coded?uint(jobs[metaBase()+r*maxBlocks()+min(i,maxBlocks()-1)]):0;
    bool skip=(d&(1u<<22))!=0;
    uint x=d&2047,y=(d>>11)&2047,L=2+((d>>28)&3),c=d>>30,n=1u<<L;
    bool sine=c==0 && L==2 && (d&(1u<<23))==0;
    int q=int(unpackQ(r));
    uint end=coded?n*n:0;
    uint freqLog=skip?L:min(L,(d>>24)&7);
    uint freq=1u<<freqLog;
    // Unoccupied coefficients multiply by zero in both passes. Preserve
    // the complete output and the original integer rounding after each axis.
    [loop]for(uint j=lane;j<(coded?freq*freq:0);j+=64){
        uint p=sampleOffset(x+(j&(freq-1)),y+(j>>freqLog),c);
        dequantized[j]=inverseQ(residualAt(p),q,8,L);
    }
    // Order original UAV coefficient reads before overwriting residuals.
    AllMemoryBarrierWithGroupSync();
    [loop]for(uint t=lane;t<(coded?n*freq:0);t+=64){
        uint u=t&(freq-1),v=t>>freqLog;
        int sum=64;
        if(skip){
            uint p=sampleOffset(x+u,y+v,c);
            picture[p]=uint((dequantized[t]+16)>>5)<<16;
        }else{
            [loop]for(uint k=0;k<freq;k++){
                sum+=weight(k,v,L,sine)*dequantized[k*freq+u];
            }
            verticalStage[t]=clamp(sum>>7,-32768,32767);
        }
    }
    // All coefficient loads preceded the first barrier. The horizontal
    // transform only consumes the shared vertical results.
    GroupMemoryBarrierWithGroupSync();
    [loop]for(uint t=lane;t<(skip?0:end);t+=64){
        uint u=t&(n-1),v=t>>L;
        int sum=2048;
        [loop]for(uint j=0;j<freq;j++)sum+=weight(j,u,L,sine)*verticalStage[v*freq+j];
        picture[sampleOffset(x+u,y+v,c)]=uint(clamp(sum>>12,-32768,32767))<<16;
    }
}
// Intra-only pictures have bS=2 on aligned TU edges. Each lane
// handles a four-line segment and reads at most four pixels per side.
// Adjacent segments eight pixels apart cannot overwrite those samples.
int4 side4(int idx,int step){
    return int4(picture[idx],picture[idx+step],picture[idx+2*step],picture[idx+3*step]);
}
int curvature(int4 p){return abs(p.z-2*p.y+p.x);}
bool strongSide(int4 p,int4 q,int beta,int tc){
    return abs(p.w-p.x)+abs(q.w-q.x)<(beta>>3) &&
           abs(p.x-q.x)<((5*tc+1)>>1) &&
           2*(curvature(p)+curvature(q))<(beta>>2);
}
void filterSide(int idx,int step,int4 p,int4 q,int tc,int adjust,bool strong,bool second){
    if(strong){
        int3 filtered=int3((p.z+2*(p.y+p.x+q.x)+q.y+4)>>3,
                           (p.z+p.y+p.x+q.x+2)>>2,
                           (2*p.w+3*p.z+p.y+p.x+q.x+4)>>3);
        int3 result=p.xyz+clamp(filtered-p.xyz,-2*tc,2*tc);
        picture[idx]=uint(result.x);
        picture[idx+step]=uint(result.y);
        picture[idx+2*step]=uint(result.z);
    }else{
        picture[idx]=uint(clamp(p.x+adjust,0,255));
        if(second){
            int d=((((p.z+p.x+1)>>1)-p.y+adjust)>>1);
            picture[idx+step]=uint(clamp(p.y+clamp(d,-(tc>>1),tc>>1),0,255));
        }
    }
}
void deblock(uint3 id,bool verticalEdge){
    uint c=id.z;
    uint factor=uint(c!=0);
    uint x=id.x*(verticalEdge?8:4),y=id.y*(verticalEdge?4:8);
    uint w=wide()>>factor;
    if((verticalEdge?x:y)==0 || x>=w || y>=(highY()>>factor))return;
    uint lx=x<<factor,ly=y<<factor;
    uint flags=edgeFlags(lx,ly);
    bool edge=(flags&(verticalEdge?1:2))!=0;
    bool weak=false;
    if(predictive()){
        uint px=lx-(verticalEdge?1:0),py=ly-(verticalEdge?0:1);
        uint other=edgeFlags(px,py);
        // H.265 8.7.2.4, one common reference. Inter/inter has bS=1
        // only for a coded transform edge or >=1 luma sample of motion.
        if(flags>=8 && other>=8){
            if(c!=0)return;
            weak=true;
            if(!edge || ((flags|other)&4)==0){
                int2 a=unpackVector(uint(jobs[vectorAt(lx,ly)]));
                int2 b=unpackVector(uint(jobs[vectorAt(px,py)]));
                if(all(abs(a-b)<4))return;
            }
        }else if(!edge && (flags>=8)==(other>=8))return;
    }else
    if(!edge)return;
    uint row=(y<<factor)>>5;
    int qv=int(unpackQ(row));
    if(!verticalEdge && ((y<<factor)&31)==0)qv=(qv+int(unpackQ(row-1))+1)>>1;
    if(qv<16)return;
    int beta=qv<29?qv-10:2*qv-38;
    int indexQ=qv+(weak?0:2);
    if(indexQ<18)return;
    int tc=indexQ<27?1:(indexQ<31?2:3);
    int dx=verticalEdge?1:int(w),dy=verticalEdge?int(w):1;
    int idx=int(sampleOffset(x,y,c));
    bool strong=false,sp=false,sq=false;
    if(c==0){
        int4 a=side4(idx-dx,-dx),b=side4(idx,dx);
        int4 e=side4(idx+3*dy-dx,-dx),f=side4(idx+3*dy,dx);
        int dp=curvature(a)+curvature(e),dq=curvature(b)+curvature(f);
        if(dp+dq>=beta)return;
        strong=strongSide(a,b,beta,tc) && strongSide(e,f,beta,tc);
        sp=dp<((beta+(beta>>1))>>3);
        sq=dq<((beta+(beta>>1))>>3);
    }
    [loop]for(int k=0;k<4;k++){
        int o=idx+k*dy;
        int4 p=side4(o-dx,-dx),q=side4(o,dx);
        int d=c==0?(9*(q.x-p.x)-3*(q.y-p.y)+8)>>4:(4*(q.x-p.x)+p.y-q.y+4)>>3;
        if(c==0 && !strong && abs(d)>=10*tc)continue;
        d=clamp(d,-tc,tc);
        filterSide(o-dx,-dx,p,q,tc,d,strong,sp);
        filterSide(o,dx,q,p,tc,-d,strong,sq);
    }
}
[numthreads(8,8,1)]
void movieVertical(uint3 id:SV_DispatchThreadID){deblock(id,true);}
[numthreads(8,8,1)]
void movieHorizontal(uint3 id:SV_DispatchThreadID){deblock(id,false);}

// Reuse the now-dead descriptor storage for signed 4-bit SAO corrections.
// Separate classification from application so all neighbours are original.
int correction(uint x,uint y,uint c,uint params){
    uint kind=params>>16;
    if(kind==0)return 0;
    uint loc=sampleOffset(x,y,c);
    int val=int(picture[loc]);
    uint which;
    if(kind<=32){
        which=(uint(val/8)+33-kind)&31;
        if(which>=4)return 0;
    }else{
        uint dir=kind-33;
        uint w=wide()>>uint(c!=0),h=highY()>>uint(c!=0);
        if(dir!=1 && (x==0 || x+1==w))return 0;
        if(dir!=0 && (y==0 || y+1==h))return 0;
        int dist=dir==0?1:(dir==1?int(w):(dir==2?int(w)+1:1-int(w)));
        int cls=sign(val-int(picture[int(loc)+dist]))+sign(val-int(picture[int(loc)-dist]));
        if(cls==0)return 0;
        which=uint(cls<0?cls+2:cls+1);
    }
    uint entry=(params>>(which*4))&15;
    return (entry&8)!=0?-int(entry&7):int(entry);
}
[numthreads(8,8,1)]
void movieClassify(uint3 id:SV_DispatchThreadID){
    uint c=id.z,x=id.x*8,y=id.y,shift=uint(c!=0);
    if(x>=(wide()>>shift) || y>=(highY()>>shift))return;
    uint ctu=((y<<shift)>>5)*columns()+((x<<shift)>>5);
    uint params=uint(jobs[256+ctu*3+c]);
    uint packedDelta=0;
    if(params!=0){
        [unroll]for(uint j=0;j<8;j++)packedDelta|=(uint(correction(x+j,y,c,params))&15)<<(4*j);
    }
    jobs[descBase()+sampleOffset(x,y,c)/8]=int(packedDelta);
}
[numthreads(128,1,1)]
void movieApply(uint3 tid:SV_DispatchThreadID){
    uint startPos=tid.x*8;
    if(startPos>=wide()*highY()*3/2)return;
    int v=jobs[descBase()+tid.x];
    uint planeSize=wide()*highY();
    uint row=startPos<planeSize?startPos/(32*wide()):((startPos-planeSize)%(planeSize/4))/(8*wide());
    if(jobs[80+row]!=0){
        [unroll]for(uint j=0;j<8;j++)picture[startPos+j]=0;
        return;
    }
    if(v!=0){
        [unroll]for(uint i=0;i<8;i++){
            int d=(v<<(28-4*i))>>28;
            picture[startPos+i]=uint(clamp(int(picture[startPos+i])+d,0,255));
        }
    }
}

// R16_UINT dynamic upload. Every row has an independent bounded slab.
// Prefix counts let separate CTUs populate the same ordered descriptor lists.
Buffer<uint> syntaxWords:register(t1);
uint slab(uint row){return row*columns()*2048;}
uint motionInfo(){
    if(jobs[160]!=(predictive()?0:1)||jobs[161]!=jobs[160]||jobs[162]!=0||jobs[40+rowId]!=1)return 81;
    if(predictive()&&report[stream[1]]!=0x80000000u)return 100;
    uint root=slab(rowId);
    blockCount=syntaxWords[root];codedCount=syntaxWords[root+1];
    if(max(blockCount,codedCount)>maxBlocks())return 93;
    if(!predictive())return 0;
    uint p=root+2+columns()*4;
    [loop]for(uint col=0;col<columns();col++){
        [loop]for(uint j=0;j<=16;j++){
            uint token=syntaxWords[p++];
            if(token==65535)break;
            if(j==16)return 102;
            uint x=col*32+(token&3)*8,y=rowId*32+((token>>2)&3)*8;
            uint w=8+((token>>4)&3)*8,h=8+((token>>6)&3)*8;
            bool merge=(token&8192)!=0;
            uint idx=(token>>8)&7,excluded=(token>>11)&3;
            int2 diff=0;
            if(!merge){
                diff=unpackVector(syntaxWords[p]|(syntaxWords[p+1]<<16));p+=2;
            }
            uint mv=packVector(unpackVector(spatialVector(x,y,w,h,idx,merge,excluded))+diff);
            if(mv==0x80008000u)return 102;
            [loop]for(uint py=y;py<y+h;py+=8){
                [loop]for(uint px=x;px<x+w;px+=8){
                    jobs[vectorAt(px,py)]=int(mv);
                    jobs[edgeAt(px,py)]=(token&16384)!=0?8192:4096;
                }
            }
        }
    }
    return 0;
}
[numthreads(1,1,1)]
void cpuRows(uint3 id:SV_GroupID){
    rowId=id.x;blockCount=0;codedCount=0;
    uint code=motionInfo();
    scheduleRow(code);
}
[numthreads(32,1,1)]
void cpuBlocks(uint3 id:SV_DispatchThreadID){
    uint col=id.x,r=id.y;
    if(col>=columns()||jobs[80+r]!=0)return;
    uint root=slab(r),entry=root+2+4*col;
    uint p=root+syntaxWords[entry]+(syntaxWords[entry+1]<<16);
    uint intraIndex=syntaxWords[entry+2],transformIndex=syntaxWords[entry+3];
    [unroll]for(uint plane=0;plane<3;plane++){
        jobs[256+3*(r*columns()+col)+plane]=int(syntaxWords[p]|(syntaxWords[p+1]<<16));p+=2;
    }
    [loop]for(uint b=0;b<96;b++){
        uint loc=syntaxWords[p++];
        if(loc==65535)break;
        uint x=32*col+(loc&31),y=32*r+((loc>>5)&31);
        if(loc>=32768){tagEdges(x,y,(loc>>10)&7);continue;}
        uint flags=syntaxWords[p++];
        uint c=flags&3,L=2+((flags>>2)&3),mode=(flags>>4)&63;
        bool coded=(flags&2048)!=0,inter=mode==35;
        uint sx=((x>>uint(c!=0))>>L)<<L,sy=((y>>uint(c!=0))>>L)<<L;
        uint pos=sx|(sy<<11)|((L-2)<<28)|(c<<30);
        if(!inter)jobs[blockIndex(r,intraIndex++)]=int(pos|(mode<<22));
        if(c==0){
            tagEdges(sx,sy,L);
            if(inter&&coded){
                [loop]for(uint dy=0;dy<(1u<<L);dy+=4)
                    [loop]for(uint dx=0;dx<(1u<<L);dx+=4)markEdge(sx+dx,sy+dy,4);
            }
        }
        if(!coded)continue;
        // Track the occupied coefficient square during unpack. Descriptor
        // bits 24..26 hold log2(side), with zero for DC only.
        uint maxAxis=0;
        uint order=0;
        if(L<=(c!=0?2:3))order=(mode>=6&&mode<=14)?2:((mode>=22&&mode<=30)?1:0);
        uint side=1u<<(L-2);
        [loop]for(uint t=0;t<side*side;t++){
            uint g=syntaxWords[p++],mask=syntaxWords[p++];
            uint2 startXY=uint2(sx,sy)+4*scanCoord(g,side,order);
            [loop]while(mask!=0){
                uint k=firstbithigh(mask);mask^=1u<<k;
                uint2 xy=startXY+scanCoord(k,4,order);
                maxAxis=max(maxAxis,max(xy.x-sx,xy.y-sy));
                picture[sampleOffset(xy.x,xy.y,c)]=syntaxWords[p++]<<16;
            }
            if(g==0)break;
        }
        uint occupied=maxAxis==0?0:1+uint(firstbithigh(maxAxis));
        jobs[metaBase()+r*maxBlocks()+transformIndex++]=int(pos|(((flags>>10)&1)<<22)|(uint(inter)<<23)|(occupied<<24));
    }
}

// The live path never stages status or picture data. A failed slice
// invalidates the reference chain until the next complete IDR.
[numthreads(1,1,1)]
void liveFinish(){
    uint ok=0x80000000u;
    [loop]for(uint r=0;r<slices();r++){
        if(jobs[80+r]!=0)ok=0;
    }
    report[stream[2]]=ok;
}
RWTexture2D<unorm float4> outputRgb:register(u4);
float planeValue(float2 pos,uint c){
    uint shift=uint(c!=0);
    uint2 limit=(uint2(wide(),stream[4])>>shift)-1;
    float2 xy=clamp(pos,0,float2(limit));
    uint2 a=uint2(xy),b=min(a+1,limit);
    float2 t=frac(xy);
    float upper=lerp(float(picture[sampleOffset(a.x,a.y,c)]),float(picture[sampleOffset(b.x,a.y,c)]),t.x);
    float lower=lerp(float(picture[sampleOffset(a.x,b.y,c)]),float(picture[sampleOffset(b.x,b.y,c)]),t.x);
    return lerp(upper,lower,t.y);
}
[numthreads(16,8,1)]
void liveDisplay(uint3 id:SV_DispatchThreadID){
    uint w,h;
    outputRgb.GetDimensions(w,h);
    if(id.x>=w || id.y>=h)return;
    float2 src=float2(wide(),stream[4]);
    float2 dst=float2(w,h);
    float scale=min(dst.x/src.x,dst.y/src.y);
    float2 pixel=(float2(id.xy)+0.5-(dst-scale*src)*0.5)/scale;
    float3 rgb=0;
    if(all(pixel>=0) && all(pixel<src) && report[stream[2]]!=0){
        float luma;
        [branch]if(w==wide() && h==stream[4])luma=float(picture[id.y*w+id.x]);
        else luma=planeValue(pixel-0.5,0);
        float y=(luma-16.0)/219.0;
        float2 uv=pixel*0.5-0.5;
        float u=(planeValue(uv,1)-128.0)/224.0;
        float v=(planeValue(uv,2)-128.0)/224.0;
        rgb=float3(y+1.5748*v,y-0.187324*u-0.468124*v,y+1.8556*u);
    }
    outputRgb[id.xy]=float4(saturate(rgb),1.0);
}
"#;
