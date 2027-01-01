pub(super) const SOURCE: &str = r#"
// NVENC Main 4:2:0, one independent slice per CTU row.
// CPU validation covers parameter sets, POC, row addresses and CABAC termination.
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
// Each 8x8 cell has four 2-bit strengths and a separate motion tag.
uint edgeAt(uint x,uint y){return edgeBase()+(y/8)*(wide()/8)+x/8;}
uint unpackQ(uint row){return uint(jobs[208+row]);}
// Each CTU can describe 96 4x4 blocks.
bool predictive(){return stream[2]!=0;}
static uint rowId;
static uint2 blockCount;
// One bounded pair of lists per independent slice. No atomics per TU.
static uint4 codedCount;
RWBuffer<uint> workSize:register(u5);
uint chunkBase(){return edgeBase()+32*ctuCount();}
cbuffer WorkLimits:register(b0){uint4 limits[14];}
// cpuRows overwrites all edge tags, including invalid rows.
[numthreads(64,1,1)]
void resetFrame(uint3 id:SV_DispatchThreadID){

    workSize[id.x]=(id.x==56 || id.x==58 || id.x==60 || id.x==62)?1:0;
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
// Final samples are 0..255 and imply zero residual on reuse. A signed
// coefficient outside +/-16384 already saturates inverseQ (minimum gain
// 640/256). Residuals beyond this range saturate the final 8-bit sample.
uint pendingValue(int v){return uint(clamp(v,-16384,16383)+32768);}
int residualAt(uint index){int v=int(picture[index]);return v<256?0:v-32768;}
uint vectorAt(uint x,uint y){return edgeAt(x,y)+16*ctuCount();}
groupshared uint fractionStart;
groupshared uint rowValid;
int2 unpackVector(uint v){return int2(int(v<<16)>>16,int(v)>>16);}
// Four disjoint indirect grids. One allocation per active row and size.
// At most 5760 transforms per row, 34 rows. Pack start/end/row in 13/13/6 bits.
uint chunkList(uint sizeId){return chunkBase()+sizeId*slices()*((maxBlocks()+63)/64);}
uint fractionBase(){return chunkList(4);}
uint saoBase(){return fractionBase()+16*ctuCount();}
uint filterBase(){return saoBase()+6*ctuCount();}
// Each list still owns ceil(96 * columns / 64) records per row.
// A 4:2:0 CTU contains at most 96/24/6/1 TUs by increasing size.
uint chunkShift(uint sizeId){return 6-2*sizeId;}
void scheduleRow(uint code){
    if(rowId==0){
        workSize[16]=1;workSize[18]=1;
        [unroll]for(uint k=0;k<4;k++){
            workSize[4*k]=k==0?16:(1u<<chunkShift(k));
            workSize[4*k+2]=1;
        }
    }
    if(code==0){
        uint first=0;
        [unroll]for(uint sizeId=0;sizeId<4;sizeId++){
            uint count=codedCount[sizeId];
            uint end=first+count;
            if(count!=0){
                uint shift=chunkShift(sizeId);
                uint chunks=(count+(1u<<shift)-1)>>shift;
                uint offset;
                InterlockedAdd(workSize[4*sizeId+1],chunks,offset);
                [loop]for(uint j=0;j<chunks;j++)
                    jobs[chunkList(sizeId)+offset+j]=int((rowId<<26)|(end<<13)|(first+(j<<shift)));
            }
            first=end;
        }
        workSize[20+rowId]=blockCount.x|(blockCount.y<<16);
    }
    jobs[80+rowId]=int(code);

}
RWBuffer<uint> priorFrame : register(u3);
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
// Maximum paired tiles: 23x15 Y + two 11x7 UV. Horizontal pass: 16x15 + two 8x7.
groupshared int refTile[499];
groupshared int horizontalTap[352];
void reconstructMotion(uint index,int pred,bool skip){
    // All interpolators return clipped samples. A true skip PU has no
    // transform data, including at a nonzero or fractional displacement.
    [branch]if(skip)picture[index]=uint(pred);
    else picture[index]=uint(clamp(pred+residualAt(index),0,255));
}
// The common pass has no groupshared storage or barriers. A fractional
// chroma vector may still have integer luma, so classify each plane.
void movieMotionImpl(uint3 gid,uint lane,bool xe){
    uint2 base=gid.xy*8;
    int tag=jobs[edgeAt(base.x,base.y)]>>12;
    if(jobs[80+(base.y>>5)]!=0 || tag==0)return;
    uint vectorBits=uint(jobs[vectorAt(base.x,base.y)]);
    // The stationary case needs neither vector expansion nor boundary math.
    [branch]if(vectorBits==0){
        uint loc=(base.y+(lane>>3))*wide()+base.x+(lane&7);
        reconstructMotion(loc,int(priorFrame[loc]),tag==2);
        if(lane<32){
            uint uv=sampleOffset((base.x>>1)+(lane&3),(base.y>>1)+((lane>>2)&3),1+(lane>>4));
            reconstructMotion(uv,int(priorFrame[uv]),tag==2);
        }
        return;
    }
    // Integer vectors in both planes use a single linear displacement
    // per plane. Border cells retain per-sample clamping below.
    int2 mv=unpackVector(vectorBits);
    int2 moved=int2(base)+(mv>>2);
    int2 chromaOrigin=int2(base>>1)+(mv>>3);
    bool chromaInside=all(chromaOrigin>=0) && all(chromaOrigin+4<=int2(wide()/2,highY()/2));
    [branch]if(all((uint2(mv)&7)==0) && chromaInside && all(moved>=0) && all(moved+8<=int2(wide(),highY()))){
        uint yIndex=(base.y+(lane>>3))*wide()+base.x+(lane&7);
        int displacement=(mv.y>>2)*int(wide())+(mv.x>>2);
        reconstructMotion(yIndex,int(priorFrame[int(yIndex)+displacement]),tag==2);
        if(lane<32){
            uint uv=sampleOffset((base.x>>1)+(lane&3),(base.y>>1)+((lane>>2)&3),1+(lane>>4));
            int delta=(mv.y>>3)*int(wide()/2)+(mv.x>>3);
            reconstructMotion(uv,int(priorFrame[int(uv)+delta]),tag==2);
        }
        return;
    }
    // When both luma phases are fractional the separate tiled kernel
    // also handles both chroma planes.
    if(all((uint2(mv)&3)!=0))return;
    [unroll]for(uint shift=0;shift<2;shift++){
        uint bits=2+shift,n=8>>shift;
        uint2 phase=uint2(mv)&((1u<<bits)-1);
        if(all(phase!=0) || (shift==1 && lane>=32))continue;
        // U and V share phases. Run the two 4x4 blocks side by side.
        uint c=shift==0?0:1+(lane>>4);
        uint2 xy=(base>>shift)+uint2(lane&(n-1),(lane>>(3-shift))&(n-1));
        uint index=sampleOffset(xy.x,xy.y,c);
        int2 at=int2(xy)+(mv>>bits);
        int2 limit=int2(wide()>>shift,highY()>>shift)-1;
        if((phase.x|phase.y)==0){
            int2 src=clamp(at,0,limit);
            reconstructMotion(index,int(priorFrame[sampleOffset(src.x,src.y,c)]),tag==2);
        }else{
            int2 axis=phase.x!=0?int2(1,0):int2(0,1);
            int2 first=at-(int(n/2)-1)*axis;
            int2 last=first+(int(n)-1)*axis;
            uint stepSize=phase.x!=0?1:wide()>>shift;
            uint phaseId=phase.x|phase.y;
            // The first luma tap at phase 3 and last at phase 1 are zero.
            uint beginTap=uint(xe && shift==0 && phaseId==3);
            uint endTap=n-uint(xe && shift==0 && phaseId==1);
            int sum=32;
            [branch]if(all(first>=0) && all(last<=limit)){
                uint addr=sampleOffset(first.x,first.y,c);
                [loop]for(uint k=beginTap;k<endTap;k++)sum+=int(priorFrame[addr+k*stepSize])*tap(c,phaseId,k);
            }else{
                [loop]for(uint k=beginTap;k<endTap;k++){
                    int2 src=clamp(first+int(k)*axis,0,limit);
                    sum+=int(priorFrame[sampleOffset(src.x,src.y,c)])*tap(c,phaseId,k);
                }
            }
            reconstructMotion(index,clamp(sum>>6,0,255),tag==2);
        }
    }
}
[numthreads(8,8,1)]
void movieMotion(uint3 gid:SV_GroupID,uint lane:SV_GroupIndex){movieMotionImpl(gid,lane,false);}
[numthreads(8,8,1)]
void movieMotionXe(uint3 gid:SV_GroupID,uint lane:SV_GroupIndex){movieMotionImpl(gid,lane,true);}
// A pair shares one filter halo only within the same prediction unit.
// Both cells have the same residual/skip tag. Keep the original row offsets.
[numthreads(64,1,1)]
void fractionalMotion(uint3 gid:SV_GroupID,uint lane:SV_GroupIndex){
    uint packed=uint(jobs[fractionBase()+gid.y]);
    uint2 base=uint2(packed&65528,packed>>16);
    bool activeCell=(packed&4)==0 && jobs[80+(base.y>>5)]==0;
    uint cells=1+((packed>>1)&1);
    int2 mv=unpackVector(uint(jobs[vectorAt(base.x,base.y)]));
    [unroll]for(uint c=0;c<3;c++){
        uint shift=uint(c!=0),bits=2+shift;
        uint n=8>>shift, stride=n*cells+n-1;
        uint2 phase=uint2(mv)&((1u<<bits)-1);
        int2 origin=int2(base>>shift)+(mv>>bits)-(int(n/2)-1);
        int2 limit=int2(wide()>>shift,highY()>>shift)-1;
        uint tile=c==0?0:(c==1?345:422);
        if(activeCell && all(phase!=0)){
            bool inside=all(origin>=0) && all(origin+int2(stride-1,2*n-2)<=limit);
            [loop]for(uint j=lane;j<stride*(2*n-1);j+=64){
                int2 src=origin+int2(j%stride,j/stride);
                if(!inside)src=clamp(src,0,limit);
                refTile[tile+j]=int(priorFrame[sampleOffset(src.x,src.y,c)]);
            }
        }
    }
    GroupMemoryBarrierWithGroupSync();
    [unroll]for(uint c=0;c<3;c++){
        uint shift=uint(c!=0),n=8>>shift,pitch=n*cells,stride=pitch+n-1;
        uint2 phase=uint2(mv)&((4u<<shift)-1);
        uint tile=c==0?0:(c==1?345:422);
        uint partial=c==0?0:(c==1?240:296);
        if(activeCell && all(phase!=0)){
            [loop]for(uint t=lane;t<pitch*(2*n-1);t+=64){
                uint addr=tile+(t/pitch)*stride+t%pitch;
                int sum=0;
                [loop]for(uint k=0;k<n;k++)sum+=refTile[addr+k]*tap(c,phase.x,k);
                horizontalTap[partial+t]=sum;
            }
        }
    }
    GroupMemoryBarrierWithGroupSync();
    [unroll]for(uint c=0;c<3;c++){
        uint shift=uint(c!=0),n=8>>shift,pitch=n*cells;
        uint2 phase=uint2(mv)&((4u<<shift)-1);
        if(activeCell && all(phase!=0)){
            uint partial=c==0?0:(c==1?240:296);
            [loop]for(uint p=lane;p<pitch*n;p+=64){
                uint2 xy=(base>>shift)+uint2(p%pitch,p/pitch);
                int acc=2048;
                [loop]for(uint i=0;i<n;i++)acc+=horizontalTap[partial+p+i*pitch]*tap(c,phase.y,i);
                reconstructMotion(sampleOffset(xy.x,xy.y,c),clamp(acc>>12,0,255),(packed&1)!=0);
            }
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
groupshared int edgeData[258];
static uint edgeOffset;
groupshared int dcPairs[64];
// Per-plane right edge of the previous transform. The existing end-of-block
// barrier publishes it. The edge-load barrier protects it from overwrite.
groupshared int precedingRight[64];
int readLeft(bool reuse,uint offset,uint k,uint address){
    [branch]if(reuse)return precedingRight[offset+(k&31)];
    return int(picture[address]);
}
int neighbor(int k){return edgeData[edgeOffset+64+k];}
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
int predictSample(uint mode,int i,int j,int n,uint L,uint c,int dc,bool xe,int3 planar){
    if(mode==1){
        if(c==0 && n<32){
            if(i==0 && j==0)return (neighbor(-1)+neighbor(1)+2*dc+2)>>2;
            if(i==0)return (neighbor(-j-1)+3*dc+2)>>2;
            if(j==0)return (neighbor(i+1)+3*dc+2)>>2;
        }
        return dc;
    }
    // Pure vertical/horizontal modes need no angular projection.
    if(mode==10 || mode==26){
        bool vertical=mode==26;
        int directionSign=vertical?1:-1;
        int along=vertical?i:j,across=vertical?j:i;
        int value=neighbor(directionSign*(along+1));
        if(c==0 && n<32 && along==0)
            value=clamp(value+((neighbor(-directionSign*(across+1))-neighbor(0))>>1),0,255);
        return value;
    }
    int dist=min(abs(int(mode)-10),abs(int(mode)-26));
    bool filtered=c==0 && n>4 && dist>(n==8?7:(n==16?1:0));
    // The diagonal modes have integer projections. Adjacent lanes
    // use the same staged edge samples without slope or inverse lookup.
    if(xe && (mode==18 || mode==2 || mode==34)){
        int refIndex=mode==18?i-j:((mode==2?-1:1)*(i+j+2));
        return refValue(refIndex,n,filtered);
    }
    if(mode==0){
        if(xe && n*n>(c==0?64:32)){
            int left=refValue(-1-j,n,filtered);
            return ((n-1-i)*left+planar.x+(n-1-j)*planar.y+(1+j)*planar.z+n)>>(L+1);
        }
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
    return p;
}
// Intra origins are aligned to four samples in each plane. Reserve the
// two low X bits only in the prediction list, never in the TU list.
uint availableEdges(uint x,uint y,uint c,uint n,uint row,uint mode){
    if(mode==1 || mode==10 || mode==26)return 0;
    uint shift=uint(c!=0);
    uint startZ=zOrder(x,y,c);
    uint flags=0;
    if(x+n<(wide()>>shift) && zOrder(x+n,y-1,c)<startZ)flags|=1;
    if(y+n<(((row+1)*32)>>shift) && zOrder(x-1,y+n,c)<startZ)flags|=2;
    return flags;
}
void moviePredictImpl(uint3 groupId,uint lane,bool xe){
    uint row=groupId.x;
    // Chroma descriptors are emitted in Cb/Cr pairs. Each half-group
    // owns one independent block and its own edges at the same Z index.
    uint halfId=groupId.y==0?0:lane>>5;
    uint plane=groupId.y+halfId;
    uint lanes=groupId.y==0?64:32;
    lane&=lanes-1;
    edgeOffset=halfId*129;
    uint dcOffset=halfId*32;
    uint base=plane==0?0:(48+16*plane)*columns();
    uint count=(limits[5+(row>>2)][row&3]>>(groupId.y==0?0:16))&65535u;
    uint prevEnd=0,prevY=0,prevN=0;
    // A constant-buffer bound keeps all lanes at the same barriers.
    [loop]for(uint block=0;block<count;block++){
        uint d=uint(jobs[blockIndex(row,base+block)]);
        uint x=d&2044,y=(d>>11)&2044,mode=(d>>22)&63,L=2+((d>>28)&3),c=d>>30;

        // Intra Y is also four-sample aligned. Bit 11 marks coded residuals.
        bool coded=(d&2048)!=0;
        uint n=1u<<L;
        // Slice origins are known from dispatch, including chroma rows.
        // Never substitute grey at an internal CU or transform boundary.
        uint shift=c==0?0u:1u;
        uint firstY=(row*32u)>>shift;
        bool adjacent=x>0 && x==prevEnd && y==prevY && n==prevN;
        bool shortEdge=mode==1 || mode==10 || mode==26;
        // Each edge spans n or 2*n samples. Extend the low L bits
        // with the availability flag to form the inclusive last index.
        uint topLimit=(n-1u)|((d&1u)<<L);
        uint leftLimit=(n-1u)|(((d>>1)&1u)<<L);
        // Split top and left edge loads across otherwise idle lanes for
        // small blocks. DC keeps its paired sum. The two chroma half-groups
        // still own disjoint banks and the same synchronization points.
        uint extent=shortEdge?n:2*n;
        // Modes 2 and 34 only sample one side, from index 2 to 2*n.
        // Even the smoothing tap nearest the corner stays on that side.
        // Keep slice and image boundaries on the shared substitution path.
        [branch]if(xe && (mode==2 || mode==34) && x>0 && y>firstY){
            bool top=mode==34;
            [loop]for(uint k=lane;k<extent;k+=lanes){
                uint tx=top?x+min(k,topLimit):x-1;
                uint ty=top?y-1:y+min(k,leftLimit);
                uint leftK=min(k,leftLimit);
                edgeData[edgeOffset+(top?65+k:63-k)]=readLeft(adjacent && !top && leftK<n,dcOffset,leftK,sampleOffset(tx,ty,c));
            }
        }else if(xe && mode!=1 && extent*2<=lanes && x>0 && y>firstY){
            if(lane<extent*2){
                bool top=lane<extent;
                uint k=lane&(extent-1);
                uint tx=top?x+min(k,topLimit):x-1;
                uint ty=top?y-1:y+min(k,leftLimit);
                uint leftK=min(k,leftLimit);
                edgeData[edgeOffset+(top?65+k:63-k)]=readLeft(adjacent && !top && leftK<n,dcOffset,leftK,sampleOffset(tx,ty,c));
            }
            if(lane==0)edgeData[edgeOffset+64]=int(picture[sampleOffset(x-1,y-1,c)]);
        }else{
            uint lastX=x-uint(x>0u);
            uint lastY=y-uint(y>firstY);
            bool origin=x==0u && y==firstY;
            // Planar consumes through n+1 and one smoothing tap.
            // A full luma edge fits 64 lanes, chroma fits its 32-lane half.
            uint needed=xe && mode==0?n+2:extent;
            [loop]for(uint k=lane;k<needed;k+=lanes){
                uint topX=x+min(k,topLimit);
                uint leftY=y+min(k,leftLimit);
                // Edge substitution uses the nearest available sample.
                uint a=sampleOffset(y>firstY?topX:lastX,lastY,c);
                uint b=sampleOffset(lastX,x>0u?leftY:lastY,c);
                int topValue=origin?128:int(picture[a]);
                int leftValue=origin?128:readLeft(adjacent && leftY-y<n,dcOffset,leftY-y,b);
                edgeData[edgeOffset+65+k]=topValue;
                edgeData[edgeOffset+63-k]=leftValue;
                // DC only reads n samples per edge.
                if(mode==1 && k<n)dcPairs[dcOffset+k]=topValue+leftValue;
            }
            if(lane==0)edgeData[edgeOffset+64]=origin?128:int(picture[sampleOffset(lastX,lastY,c)]);
        }
        GroupMemoryBarrierWithGroupSync();
        // Uniform shared-memory reads let each lane form the same DC
        // value once without a separate group barrier on every block.
        int dc=0;
        if(mode==1){
            int sum=int(n);
            [loop]for(uint r=0;r<n;r+=4){
                [unroll]for(uint j=0;j<4;j++)sum+=dcPairs[dcOffset+r+j];
            }
            dc=sum>>(L+1);
        }
        // n divides the lane count. Each lane keeps its column and
        // both planar endpoints across all rows assigned to it.
        int3 planar=0;
        if(xe && mode==0 && n*n>lanes){
            int column=int(lane&(n-1));
            bool smoothPlane=c==0 && n>4;
            planar=int3((column+1)*refValue(int(n)+1,n,smoothPlane),
                        refValue(column+1,n,smoothPlane),
                        refValue(-int(n)-1,n,smoothPlane));
        }
        [loop]for(uint t=lane;t<n*n;t+=lanes){
            uint dx=t&(n-1),dy=t>>L;
            uint loc=sampleOffset(x+dx,y+dy,c);
            int sampleYuv=predictSample(mode,int(dx),int(dy),int(n),L,c,dc,xe,planar);
            [branch]if(coded)sampleYuv+=residualAt(loc);
            int clipped=clamp(sampleYuv,0,255);
            picture[loc]=uint(clipped);
            if(dx==n-1)precedingRight[dcOffset+dy]=clipped;
        }
        prevEnd=x+n;prevY=y;prevN=n;
        // Each group owns an independent slice row and disjoint planes.
        // firstY prevents reading a preceding slice. Both chroma halves
        // share the same count from the uniform buffer. Only a successor
        // in this group needs a barrier before the next dispatch.
        if(!xe || block+1<count){AllMemoryBarrierWithGroupSync();}
    }
}
[numthreads(64,1,1)]
void moviePredict(uint3 groupId:SV_GroupID,uint lane:SV_GroupIndex){moviePredictImpl(groupId,lane,false);}
[numthreads(64,1,1)]
void moviePredictXe(uint3 groupId:SV_GroupID,uint lane:SV_GroupIndex){moviePredictImpl(groupId,lane,true);}
// Adler-32 with zero seed as used by framecrc. Reduce weighted
// contributions on device. No frame or digest leaves the GPU.
groupshared uint3 sums[128];
[numthreads(128,1,1)]
void movieCheck(uint lane:SV_GroupIndex){
    uint3 sum=0;
    uint ySize=wide()*stream[4];
    uint total=ySize+ySize/2;
    uint pad=wide()*(highY()-stream[4]);
    [loop]for(uint j=lane;j<total;j+=128){
        uint v=picture[j+(j<ySize?0:(j<ySize+ySize/4?pad:pad+pad/4))];
        sum.xy+=uint2(v,((total-j)*v)%65521);
        [branch]if(stream[0]!=0)sum.z|=v^((stream[5+(j>>2)]>>(8*(j&3)))&255);
    }
    sums[lane]=sum%65521;
    GroupMemoryBarrierWithGroupSync();
    [unroll]for(uint step=64;step>0;step>>=1){
        if(lane<step)sums[lane]+=sums[lane+step];
        GroupMemoryBarrierWithGroupSync();
    }
    if(lane==0){
        uint2 check=sums[0].xy%65521;
        uint code=0;
        [loop]for(uint row=0;row<slices();row++)if(jobs[row+80]!=0)code=uint(jobs[row+80]);
        if(code==0 && (check.x|(check.y<<16))!=stream[1])code=95;
        if(code==0 && sums[0].z!=0)code=96;
        report[stream[2]]=0x80000000u|code;
    }
}

// Separable HEVC integer transforms. The vertical result is confined to
// this group. The second pass writes the residual back into its own slot.
static const int basis[33]={90,90,90,90,89,88,87,85,83,82,80,78,75,73,70,67,64,61,57,54,50,46,43,38,36,31,25,22,18,13,9,4,0};
static const int dst4[16]={29,55,74,84,74,74,0,-74,84,-29,-74,55,55,-84,74,-29};
int weight(uint k,uint pos,uint L,bool sine){
    if(sine)return dst4[4*k+pos];
    if(k==0)return 64;
    uint a=(k*(2*pos+1)<<(5-L))&127;
    if(a>64)a=128-a;
    // Fold the index before loading. Both operands of a shader select
    // can be evaluated, including in statically unrolled specializations.
    int magnitude=basis[min(a,64u-a)];
    return a>32?-magnitude:magnitude;
}
// Each 4x4 workgroup handles four independent blocks. Larger kernels
// reserve only their own transform size, with dedicated 8x8, 16x16 and 32x32 Xe variants.
// A mirrored DCT output shares the even terms and negates the odd terms.
// Keep the DST and 4x4 blocks scalar to preserve their lane utilization.
#define TRANSFORM_JOB(L,lanes) \
    uint chunk=uint(jobs[chunkList(L-2)+id.y]); \
    uint r=chunk>>26; \
    uint stepSize=L==2?16:lanes; \
    uint lane=tid%stepSize,off=L==2?(tid/16)*16:0; \
    uint i=(chunk&8191)+id.x*(lanes/stepSize)+tid/stepSize; \
    bool coded=i<((chunk>>13)&8191); \
    uint d=coded?uint(jobs[metaBase()+r*maxBlocks()+min(i,maxBlocks()-1)]):0; \
    bool skip=(d&(1u<<22))!=0; \
    uint x=d&2047,y=(d>>11)&2047,c=d>>30,n=1u<<L; \
    bool sine=c==0 && L==2 && (d&(1u<<23))==0; \
    int gain=inverseGain[min(unpackQ(r),29u)]; \
    uint end=coded?n*n:0; \
    uint freqLog=skip?uint(L):min(uint(L),(d>>24)&7u); \
    uint freq=1u<<freqLog; \
    bool dcOnly=coded && freqLog==0 && !sine && !skip;

#define INNER_STAGE(L,SRC,DST) \
        if(L>=4){ \
            uint gap=step/2; \
            int k1=0,k3=0,k5=0,k7=0; \
            if(freq>n/8)k1=SRC[addr+gap]; \
            if(freq>3*(n/8))k3=SRC[addr+3*gap]; \
            if(freq>5*(n/8))k5=SRC[addr+5*gap]; \
            if(freq>7*(n/8))k7=SRC[addr+7*gap]; \
            int t0=89*k1+75*k3+50*k5+18*k7; \
            int t1=75*k1-18*k3-89*k5-50*k7; \
            int t2=50*k1-89*k3+18*k5+75*k7; \
            int t3=18*k1-50*k3+75*k5-89*k7; \
            DST[dest]=dc+b+odd0+t0; \
            DST[dest+inc]=dc-b+odd1+t1; \
            DST[dest+2*inc]=dc-b-odd1+t2; \
            DST[dest+3*inc]=dc+b-odd0+t3; \
            DST[dest+4*inc]=dc+b-odd0-t3; \
            DST[dest+5*inc]=dc-b-odd1-t2; \
            DST[dest+6*inc]=dc-b+odd1-t1; \
            DST[dest+7*inc]=dc+b+odd0-t0; \
        }else{ \
            DST[dest]=dc+b+odd0; \
            DST[dest+inc]=dc-b+odd1; \
            DST[dest+2*inc]=dc-b-odd1; \
            DST[dest+3*inc]=dc+b-odd0; \
        }

#define INVERSE_KERNEL(NAME,L,lanes,SIZE,VSTAGE,DEQUANT) \
groupshared int VSTAGE[SIZE]; \
groupshared int DEQUANT[SIZE]; \
 \
[numthreads(lanes,1,1)] \
void NAME(uint3 id:SV_GroupID,uint tid:SV_GroupIndex){ \
    TRANSFORM_JOB(L,lanes) \
    [loop]for(uint j=lane;j<(coded?freq*freq:0);j+=stepSize){ \
        uint p=sampleOffset(x+(j&(freq-1)),y+(j>>freqLog),c); \
        int value=inverseQ(residualAt(p),gain,L); \
        if(dcOnly)value=(2048+64*((64+64*value)>>7))>>12; \
        DEQUANT[off+j]=value; \
    } \
    AllMemoryBarrierWithGroupSync(); \
    /* Fuse up to three inner butterfly levels before the first shared store. */  \
    if(L>=3 && coded && !skip && !dcOnly && lane<freq){ \
        uint lineId=lane; \
        uint addr=lineId,step=(n/4)*freq; \
        uint dest=lineId,inc=freq; \
        int dc=64+64*DEQUANT[addr]; \
        int b=0,a=0,d3=0; \
        if(freq>n/4)a=DEQUANT[addr+step]; \
        if(freq>n/2)b=64*DEQUANT[addr+2*step]; \
        if(freq>3*(n/4))d3=DEQUANT[addr+3*step]; \
        int odd0=83*a+36*d3,odd1=36*a-83*d3; \
        INNER_STAGE(L,DEQUANT,VSTAGE) \
    } \
    if(L>=3){GroupMemoryBarrierWithGroupSync();} \
    /* Expand the nested even transforms above size 8 through N/2. */ \
    /* Mirrored outputs share the unrounded even term. */ \
    [unroll]for(uint level=4;level<(L>=3?L:1);level++){ \
        uint halfSize=1u<<(level-1),stride=n>>level; \
        uint lines=freq; \
        [loop]for(uint q=lane;q<((coded && !dcOnly && !skip)?lines*halfSize:0);q+=stepSize){ \
            uint pos=q>>freqLog,lineId=q&(freq-1); \
            uint start=lineId,pitch=freq; \
            uint outBase=lineId,outPitch=freq; \
            int evenPart=VSTAGE[outBase+pos*outPitch]; \
            int oddPart=0; \
            [loop]for(uint k=stride;k<freq;k+=2*stride) \
                oddPart+=weight(k,pos,L,false)*DEQUANT[start+k*pitch]; \
            VSTAGE[outBase+pos*outPitch]=evenPart+oddPart; \
            VSTAGE[outBase+(2*halfSize-1-pos)*outPitch]=evenPart-oddPart; \
        } \
        GroupMemoryBarrierWithGroupSync(); \
    } \
    uint paired=uint(L>=3 && !skip); \
    [loop]for(uint t=lane;t<((coded && !dcOnly)?((n*freq)>>paired):0);t+=stepSize){ \
        uint u=t&(freq-1),v=t>>freqLog; \
        if(skip){ \
            uint p=sampleOffset(x+u,y+v,c); \
            picture[p]=pendingValue((DEQUANT[off+t]+16)>>5); \
        }else if(L>=3){ \
            int evenV=VSTAGE[off+t],oddV=0; \
            [loop]for(uint k=1;k<freq;k+=2){ \
                oddV+=weight(k,v,L,false)*DEQUANT[off+k*freq+u]; \
            } \
            VSTAGE[off+t]=clamp((evenV+oddV)>>7,-32768,32767); \
            VSTAGE[off+(n-1-v)*freq+u]=clamp((evenV-oddV)>>7,-32768,32767); \
        }else{ \
            int sum=64; \
            [loop]for(uint k=0;k<freq;k++)sum+=weight(k,v,L,sine)*DEQUANT[off+k*freq+u]; \
            VSTAGE[off+t]=clamp(sum>>7,-32768,32767); \
        } \
    } \
    GroupMemoryBarrierWithGroupSync(); \
    /* Fuse up to three inner butterfly levels before the first shared store. */  \
    if(L>=3 && coded && !skip && !dcOnly && lane<n){ \
        uint lineId=lane; \
        uint addr=lineId*freq,step=(n/4)*1; \
        uint dest=lineId*n,inc=1; \
        int dc=2048+64*VSTAGE[addr]; \
        int b=0,a=0,d3=0; \
        if(freq>n/4)a=VSTAGE[addr+step]; \
        if(freq>n/2)b=64*VSTAGE[addr+2*step]; \
        if(freq>3*(n/4))d3=VSTAGE[addr+3*step]; \
        int odd0=83*a+36*d3,odd1=36*a-83*d3; \
        INNER_STAGE(L,VSTAGE,DEQUANT) \
    } \
    if(L>=3){GroupMemoryBarrierWithGroupSync();} \
    /* Expand the nested even transforms above size 8 through N/2. */ \
    /* Mirrored outputs share the unrounded even term. */ \
    [unroll]for(uint level=4;level<(L>=3?L:1);level++){ \
        uint halfSize=1u<<(level-1),stride=n>>level; \
        uint lines=n; \
        [loop]for(uint q=lane;q<((coded && !dcOnly && !skip)?lines*halfSize:0);q+=stepSize){ \
            uint pos=q>>L,lineId=q&(n-1); \
            uint start=lineId*freq,pitch=1; \
            uint outBase=lineId*n,outPitch=1; \
            int evenPart=DEQUANT[outBase+pos*outPitch]; \
            int oddPart=0; \
            [loop]for(uint k=stride;k<freq;k+=2*stride) \
                oddPart+=weight(k,pos,L,false)*VSTAGE[start+k*pitch]; \
            DEQUANT[outBase+pos*outPitch]=evenPart+oddPart; \
            DEQUANT[outBase+(2*halfSize-1-pos)*outPitch]=evenPart-oddPart; \
        } \
        GroupMemoryBarrierWithGroupSync(); \
    } \
    uint pairShift=uint(L>=3); \
    [loop]for(uint t=lane;t<(skip?0:(end>>pairShift));t+=stepSize){ \
        uint u=t&((n>>pairShift)-1),v=t>>(L-pairShift); \
        int evenSum=2048,oddSum=0; \
        if(dcOnly)evenSum=DEQUANT[off]; \
        else if(L>=3){ \
            evenSum=DEQUANT[off+v*n+u]; \
            [loop]for(uint j=1;j<freq;j+=2){ \
                oddSum+=weight(j,u,L,false)*VSTAGE[off+v*freq+j]; \
            } \
        }else{[loop]for(uint j=0;j<freq;j++)evenSum+=weight(j,u,L,sine)*VSTAGE[off+v*freq+j];} \
        picture[sampleOffset(x+u,y+v,c)]=pendingValue(dcOnly?evenSum:((evenSum+oddSum)>>12)); \
        if(L>=3)picture[sampleOffset(x+n-1-u,y+v,c)]=pendingValue(dcOnly?evenSum:((evenSum-oddSum)>>12)); \
    } \
}
// On Xe each lane owns a mirrored pair. Keep the 8-point even
// butterfly in registers, avoiding a shared-memory round trip per axis.
// Rows are output positions 0..3, columns are odd frequencies 1,3,5,7.
static const int4 odd8[4]={
    int4(89,75,50,18),int4(75,-18,-89,-50),
    int4(50,-89,18,75),int4(18,-50,75,-89)
};
int2 mirrored8(int4 e,int4 o,uint pos,int bias){
    int a=64*(e.x+((pos==0 || pos==3)?e.z:-e.z))+bias;
    int b=(pos==0 || pos==3)?83*e.y+36*e.w:36*e.y-83*e.w;
    int evenPart=pos<2?a+b:a-b;
    int4 terms=odd8[pos]*o;
    int oddPart=terms.x+terms.y+terms.z+terms.w;
    return int2(evenPart+oddPart,evenPart-oddPart);
}
groupshared int xeCoeff[64];
groupshared int xeVertical[64];
[numthreads(32,1,1)]
void inverse8Xe(uint3 id:SV_GroupID,uint tid:SV_GroupIndex){
    TRANSFORM_JOB(3,32)
    uint col=tid&7,pos=tid>>3;
    // Each lane initializes both slots unconditionally. Skip forces
    // freq=8 in TRANSFORM_JOB and uses the same inverseQ as inverse8.
    // Only the full butterfly path consumes xeVertical after the barrier.
    [unroll]for(uint halfIndex=0;halfIndex<2;halfIndex++){
        uint j=tid+32*halfIndex;
        uint v=j>>3;
        int value=0;
        [branch]if(coded && col<freq && v<freq){
            value=inverseQ(residualAt(sampleOffset(x+col,y+v,c)),gain,3);
            if(dcOnly)value=(2048+64*((64+64*value)>>7))>>12;
        }
        xeCoeff[j]=value;
    }
    AllMemoryBarrierWithGroupSync();
    if(coded && !skip && !dcOnly){
        int4 e=int4(xeCoeff[col],xeCoeff[col+16],xeCoeff[col+32],xeCoeff[col+48]);
        int4 o=int4(xeCoeff[col+8],xeCoeff[col+24],xeCoeff[col+40],xeCoeff[col+56]);
        int2 pair=clamp(mirrored8(e,o,pos,64)>>7,-32768,32767);
        xeVertical[tid]=pair.x;
        xeVertical[(7-pos)*8+col]=pair.y;
    }
    GroupMemoryBarrierWithGroupSync();
    if(!coded)return;
    uint row=col*8;
    int2 result;
    if(dcOnly)result=xeCoeff[0];
    else if(skip)result=(int2(xeCoeff[row+pos],xeCoeff[row+7-pos])+16)>>5;
    else{
        int4 e=int4(xeVertical[row],xeVertical[row+2],xeVertical[row+4],xeVertical[row+6]);
        int4 o=int4(xeVertical[row+1],xeVertical[row+3],xeVertical[row+5],xeVertical[row+7]);
        result=mirrored8(e,o,pos,2048)>>12;
    }
    picture[sampleOffset(x+pos,y+col,c)]=pendingValue(result.x);
    picture[sampleOffset(x+7-pos,y+col,c)]=pendingValue(result.y);
}
// Each Xe lane owns a 16-point mirrored pair. Fold the even
// frequencies into the existing 8-point butterfly without rounding.
groupshared int xe16[256];
int2 mirrored16(uint base,uint stride,uint pos,int bias){
    int4 e=int4(xe16[base],xe16[base+4*stride],xe16[base+8*stride],xe16[base+12*stride]);
    int4 o=int4(xe16[base+2*stride],xe16[base+6*stride],xe16[base+10*stride],xe16[base+14*stride]);
    int2 pair=mirrored8(e,o,min(pos,7u-pos),bias);
    int evenPart=pos<4?pair.x:pair.y;
    int oddPart=0;
    [unroll]for(uint k=1;k<16;k+=2)
        oddPart+=weight(k,pos,4,false)*xe16[base+k*stride];
    return int2(evenPart+oddPart,evenPart-oddPart);
}
[numthreads(128,1,1)]
void inverse16Xe(uint3 id:SV_GroupID,uint tid:SV_GroupIndex){
    TRANSFORM_JOB(4,128)
    uint col=tid&15,pos=tid>>4;
    [unroll]for(uint part=0;part<2;part++){
        uint v=pos+8*part;
        int value=0;
        [branch]if(coded && col<freq && v<freq){
            value=inverseQ(residualAt(sampleOffset(x+col,y+v,c)),gain,4);
            if(dcOnly)value=(2048+64*((64+64*value)>>7))>>12;
        }
        xe16[16*v+col]=value;
    }
    AllMemoryBarrierWithGroupSync();
    int2 vertical=0;
    if(coded && !skip && !dcOnly && col<freq)
        vertical=clamp(mirrored16(col,16,pos,64)>>7,-32768,32767);
    // Reuse the same 1 KiB tile after all coefficient reads finish.
    GroupMemoryBarrierWithGroupSync();
    if(!skip && !dcOnly){
        xe16[tid]=vertical.x;
        xe16[(15-pos)*16+col]=vertical.y;
    }
    GroupMemoryBarrierWithGroupSync();
    if(!coded)return;
    uint row=col*16;
    int2 result;
    if(dcOnly)result=xe16[0];
    else if(skip)result=(int2(xe16[row+pos],xe16[row+15-pos])+16)>>5;
    else result=mirrored16(row,1,pos,2048)>>12;
    picture[sampleOffset(x+pos,y+col,c)]=pendingValue(result.x);
    picture[sampleOffset(x+15-pos,y+col,c)]=pendingValue(result.y);
}
INVERSE_KERNEL(inverse4,2,64,64,inverse4V,inverse4D)
INVERSE_KERNEL(inverse8,3,64,64,inverse8V,inverse8D)
INVERSE_KERNEL(inverse16,4,64,256,inverse16V,inverse16D)
INVERSE_KERNEL(inverse32,5,128,1024,inverse32V,inverse32D)
INVERSE_KERNEL(inverse32Xe,5,64,1024,inverse32XeV,inverse32XeD)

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
        if(second && tc>1){
            int d=((((p.z+p.x+1)>>1)-p.y+adjust)>>1);
            picture[idx+step]=uint(clamp(p.y+clamp(d,-(tc>>1),tc>>1),0,255));
        }
    }
}
// Plane-local segment coordinates, in units of samples.
void deblock(uint x,uint y,uint c,bool verticalEdge){
    uint factor=uint(c!=0);
    uint w=wide()>>factor;
    if((verticalEdge?x:y)==0 || x>=w || y>=(highY()>>factor))return;
    uint lx=x<<factor,ly=y<<factor;
    // CPU has resolved both half-edges, including inter-slice seams.
    uint shift=verticalEdge?((ly&4)>>1):4+((lx&4)>>1);
    uint strength=(uint(jobs[edgeAt(lx,ly)])>>shift)&3;
    if(strength==0 || (c!=0 && strength!=2))return;
    bool weak=strength==1;
    uint row=ly>>5;
    int qv=int(unpackQ(row));
    if(!verticalEdge && ((y<<factor)&31)==0)qv=(qv+int(unpackQ(row-1))+1)>>1;
    if(qv<16)return;
    int beta=qv<29?qv-10:2*qv-38;
    int indexQ=qv+(weak?0:2);
    if(indexQ<18)return;
    int tc=indexQ<27?1:(indexQ<31?2:3);
    int dx=verticalEdge?1:int(w),dy=verticalEdge?int(w):1;
    int idx=int(sampleOffset(x,y,c));
    // Chroma only uses the two nearest samples on each side.
    if(c!=0){
        [unroll]for(int lineIndex=0;lineIndex<4;lineIndex++){
            int pos=idx+lineIndex*dy;
            int p0=int(picture[pos-dx]),q0=int(picture[pos]);
            int delta=clamp((4*(q0-p0)+int(picture[pos-2*dx])-int(picture[pos+dx])+4)>>3,-tc,tc);
            if(delta!=0){
                picture[pos-dx]=uint(clamp(p0+delta,0,255));
                picture[pos]=uint(clamp(q0-delta,0,255));
            }
        }
        return;
    }
    bool strong,sp,sq;
    int4 a=side4(idx-dx,-dx),b=side4(idx,dx);
    int4 e=side4(idx+3*dy-dx,-dx),f=side4(idx+3*dy,dx);
    int dp=curvature(a)+curvature(e),dq=curvature(b)+curvature(f);
    if(dp+dq>=beta)return;
    strong=strongSide(a,b,beta,tc) && strongSide(e,f,beta,tc);
    sp=dp<((beta+(beta>>1))>>3);
    sq=dq<((beta+(beta>>1))>>3);
    [unroll]for(int k=0;k<4;k++){
        int o=idx+k*dy;
        int4 p=k==0?a:(k==3?e:side4(o-dx,-dx));
        int4 q=k==0?b:(k==3?f:side4(o,dx));
        int d=(9*(q.x-p.x)-3*(q.y-p.y)+8)>>4;
        if(!strong && abs(d)>=10*tc)continue;
        d=clamp(d,-tc,tc);
        filterSide(o-dx,-dx,p,q,tc,d,strong,sp);
        filterSide(o,dx,q,p,tc,-d,strong,sq);
    }
}
// One CTU per group. Xe reuses 16 lanes for chroma. The 64-thread
// profile assigns separate lanes. IDR uses a dense grid without atomics.
void filterCtu(uint slot,uint lane,bool verticalEdge,bool xe){
    uint entry=slot|0xff0000u;
    [branch]if(predictive())entry=uint(jobs[filterBase()+slot]);
    uint strengths=entry>>16;
    uint mask=verticalEdge?15u:240u;
    if((strengths&mask)==0)return;
    uint ctu=entry&65535u;
    uint2 origin=32*uint2(ctu%columns(),ctu/columns());
    uint2 luma=verticalEdge?uint2((lane&3)*8,(lane>>2)*4):uint2((lane&7)*4,(lane>>3)*8);
    if(lane<32)deblock(origin.x+luma.x,origin.y+luma.y,0,verticalEdge);
    if(!xe){
        if(lane<32)return;
        lane-=32u;
    }
    if(lane<16 && (strengths&(verticalEdge?2u:32u))!=0){
        uint i=lane&7;
        uint2 uv=verticalEdge?uint2((i&1)*8,(i>>1)*4):uint2((i&3)*4,(i>>2)*8);
        uv+=origin>>1;
        deblock(uv.x,uv.y,1+(lane>>3),verticalEdge);
    }
}
[numthreads(32,1,1)]
void movieVerticalXe(uint3 id:SV_GroupID,uint lane:SV_GroupIndex){filterCtu(id.y,lane,true,true);}
[numthreads(32,1,1)]
void movieHorizontalXe(uint3 id:SV_GroupID,uint lane:SV_GroupIndex){filterCtu(id.y,lane,false,true);}
[numthreads(64,1,1)]
void movieVertical(uint3 id:SV_GroupID,uint lane:SV_GroupIndex){filterCtu(id.y,lane,true,false);}
[numthreads(64,1,1)]
void movieHorizontal(uint3 id:SV_GroupID,uint lane:SV_GroupIndex){filterCtu(id.y,lane,false,false);}

// Reuse the now-dead descriptor storage for signed 4-bit SAO corrections.
// Separate classification from application so all neighbours are original.
int saoEntry(uint params,uint which){
    uint entry=(params>>(which*4))&15;
    return (entry&8)!=0?-int(entry&7):int(entry);
}
// Horizontal EO. The right comparison becomes the negated left
// comparison of the next pixel. Clamp both halo reads to this row.
uint horizontalSao(uint loc,uint x,uint w,uint params){
    int current=int(picture[loc]);
    int left=sign(current-int(picture[loc-uint(x!=0)]));
    uint packed=0;
    [unroll]for(uint j=0;j<8;j++){
        int next=int(picture[loc+min(j+1,w-x-1)]);
        int right=sign(current-next);
        int cls=left+right;
        uint which=uint(cls<0?cls+2:cls+1);
        int delta=(x+j==0 || x+j+1==w || cls==0)?0:saoEntry(params,which);
        packed|=(uint(delta)&15)<<(4*j);
        left=-right;
        current=next;
    }
    return packed;
}
int correction(uint x,uint y,uint c,uint params,uint loc){
    uint kind=params>>16;
    if(kind==0)return 0;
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
    return saoEntry(params,which);
}
// Each entry owns a disjoint 16x16 area. Both passes consume the same
// compact list, so no delta from an inactive area can survive into apply.
uint saoLocation(uint slot,uint lane,out uint x,out uint y,out uint c,out uint ctu){
    uint record=uint(jobs[saoBase()+slot]);
    ctu=record>>3;
    uint part=record&7;
    c=part<4?0:part-3;
    uint size=c==0?32:16;
    x=(ctu%columns())*size+(part&1)*16*uint(c==0)+(lane&1)*8;
    y=(ctu/columns())*size+((part&2)<<3)+(lane>>1);
    return sampleOffset(x,y,c);
}
// Vertical and diagonal modes traverse eight rows. Each row is a
// permutation of 16 lanes. Wrapping changes ownership, never the filter
// neighbourhood: restart at the real neighbour on the other side.
int saoStep(uint kind){return kind==34?0:(kind==35?1:-1);}
uint stripeX(uint lane,uint j,int stepX){
    return uint(int(lane&15)+int(j)*stepX)&15u;
}
uint stripeDelta(uint lane,uint x,uint y,uint c,uint params){
    uint w=wide()>>uint(c!=0),h=highY()>>uint(c!=0);
    uint x0=x&~15u,y0=(y&~15u)+8*(lane>>4);
    int dx=saoStep(params>>16);
    int dist=int(w)+dx;
    int val=0,previous=0;
    uint packed=0;
    [unroll]for(uint j=0;j<8;j++){
        uint col=stripeX(lane,j,dx);
        uint px=x0+col,py=y0+j;
        int idx=int(sampleOffset(px,py,c));
        bool before=py!=0 && (dx==0 || (dx>0?px!=0:px+1<w));
        bool after=py+1<h && (dx==0 || (dx>0?px+1<w:px!=0));
        if(j==0 || (dx>0 && col==0) || (dx<0 && col==15)){
            val=int(picture[idx]);
            previous=sign(val-int(picture[before?idx-dist:idx]));
        }
        int next=int(picture[after?idx+dist:idx]);
        int following=sign(val-next);
        int cls=previous+following;
        uint which=uint(cls<0?cls+2:cls+1);
        int delta=before && after && cls!=0?saoEntry(params,which):0;
        packed|=(uint(delta)&15)<<(4*j);
        previous=-following;
        val=next;
    }
    return packed;
}
[numthreads(32,1,1)]
void movieClassify(uint3 gid:SV_GroupID,uint lane:SV_GroupIndex){
    uint x,y,c,ctu;
    uint loc=saoLocation(gid.y,lane,x,y,c,ctu);
    uint params=uint(jobs[256+ctu*3+c]);
    uint packedDelta=0;
    [branch]if((params>>16)==33){
        packedDelta=horizontalSao(loc,x,wide()>>uint(c!=0),params);
    }else if((params>>16)>=34){
        packedDelta=stripeDelta(lane,x,y,c,params);
    }else{
        [unroll]for(uint j=0;j<8;j++)packedDelta|=(uint(correction(x+j,y,c,params,loc+j))&15)<<(4*j);
    }
    jobs[descBase()+loc/8]=int(packedDelta);
}
[numthreads(32,1,1)]
void movieApply(uint3 gid:SV_GroupID,uint lane:SV_GroupIndex){
    uint x,y,c,ctu;
    uint startPos=saoLocation(gid.y,lane,x,y,c,ctu);
    int v=jobs[descBase()+startPos/8];
    if(jobs[80+ctu/columns()]!=0){
        [unroll]for(uint j=0;j<8;j++)picture[startPos+j]=0;
        return;
    }
    if(v!=0){
        uint kind=uint(jobs[256+ctu*3+c])>>16;
        [unroll]for(uint i=0;i<8;i++){
            int d=(v<<(28-4*i))>>28;
            if(d!=0){
                uint address=startPos+i;
                if(kind>=34){
                    uint px=(x&~15u)+stripeX(lane,i,saoStep(kind));
                    uint py=(y&~15u)+8*(lane>>4)+i;
                    address=sampleOffset(px,py,c);
                }
                picture[address]=uint(clamp(int(picture[address])+d,0,255));
            }
        }
    }
}

// R16_UINT dynamic upload. Every row has an independent bounded slab.
// Prefix counts let separate CTUs populate the same ordered descriptor lists.
Buffer<uint> syntaxWords:register(t1);
uint slab(uint row){return row*columns()*2048;}
uint rowStatus(uint root){
    if(predictive()&&report[stream[1]]!=0x80000000u)return 100;
    blockCount=uint2(syntaxWords[root],syntaxWords[root+1]);
    codedCount=uint4(syntaxWords[root+3],syntaxWords[root+4],syntaxWords[root+5],syntaxWords[root+6]);
    if(blockCount.x>64*columns() || blockCount.y>16*columns() ||
       codedCount.x+codedCount.y+codedCount.z+codedCount.w>maxBlocks())return 93;
    if(any(codedCount>columns()*uint4(96,24,6,1)))return 93;
    uint count=syntaxWords[root+2]>>5;
    if(count>16*columns())return 102;
    uint offset=0;
    if(count!=0)InterlockedAdd(workSize[17],count,offset);
    fractionStart=offset;
    return 0;
}
// CPU supplies 16 cell tags, a two-axis fraction mask and signed vector
// pairs at partition origins. Parallel expansion needs no spatial walk.
[numthreads(32,1,1)]
void cpuRows(uint3 id:SV_GroupID,uint lane:SV_GroupIndex){
    rowId=id.x;
    uint root=slab(rowId);
    if(lane==0){
        jobs[208+rowId]=int(syntaxWords[root+2]&31);
        uint code=rowStatus(root);
        rowValid=uint(code==0);
        scheduleRow(code);
    }
    GroupMemoryBarrierWithGroupSync();
    if(rowValid==0){
        [loop]for(uint j=lane;j<16*columns();j+=32)
            jobs[edgeBase()+rowId*16*columns()+j]=0;
        return;
    }
    uint stride=wide()>>3;
    [loop]for(uint i=lane;i<16*columns();i+=32){
        uint col=i>>4, localId=i&15;
        uint base=root+7+8*columns()+49*col;
        uint tag=syntaxWords[base+localId];
        uint x=4*col+(localId&3),y=rowId*4+(localId>>2);
        uint cell=y*stride+x;
        jobs[edgeBase()+cell]=int(tag&0x30ffu);
        [branch]if((tag&0x3000u)!=0){
            uint mv=0;
            [branch]if((tag&16384)==0){
                uint p=base+17+2*((tag>>8)&15);
                mv=syntaxWords[p]|(syntaxWords[p+1]<<16);
            }
            jobs[edgeBase()+16*ctuCount()+cell]=int(mv);
            uint mask=syntaxWords[base+16],bit=1u<<localId;
            if((mask&bit)!=0){
                uint prefix=syntaxWords[root+8+8*col]>>1;
                uint dst=fractionStart+prefix+countbits(mask&(bit-1));
                // Same CTU-local partition origin and type imply identical vectors.
                uint sibling=localId^1u;
                bool pair=(mask&(1u<<sibling))!=0 && ((tag^syntaxWords[base+sibling])&0x7f00u)==0;
                uint flags=pair?((localId&1)==0?2u:4u):0u;
                jobs[fractionBase()+dst]=int(((tag>>13)&1)|flags|(x<<3)|((y<<3)<<16));
            }
        }
    }
}
// At most six records and one reservation per CTU. Invalid rows must
// clear even their inactive planes before this surface can be reused.
void scheduleSao(uint ctu,uint active){
    if(active==0)return;
    uint count=((active&1)<<2)+countbits(active>>1);
    uint dst;
    InterlockedAdd(workSize[57],count,dst);
    dst+=saoBase();
    if((active&1)!=0){
        [unroll]for(uint q=0;q<4;q++)jobs[dst+q]=int(ctu*8+q);
        dst+=4;
    }
    if((active&2)!=0)jobs[dst++]=int(ctu*8+4);
    if((active&4)!=0)jobs[dst]=int(ctu*8+5);
}
// The diagonal 4x4 scan fits in two immediate 2-bit coordinate tables.
// Avoid indexing the larger group-scan table inside the coefficient loop.
uint2 coeffXY(uint k,uint order){
    if(order==1)return uint2(k&3,k>>2);
    if(order==2)return uint2(k>>2,k&3);
    return (uint2(0xfb9e4910u,0xedb1b184u)>>(2*k))&3u;
}
void unpackBlocks(uint col,uint r,bool xe){
    if(col>=columns())return;
    uint ctu=r*columns()+col;
    if(jobs[80+r]!=0){
        [unroll]for(uint j=0;j<3;j++)jobs[256+3*ctu+j]=0;
        scheduleSao(ctu,7);
        return;
    }
    uint root=slab(r),entry=root+7+8*col;
    uint p=root+syntaxWords[entry]+((syntaxWords[entry+1]&1)<<16);
    uint yIndex=syntaxWords[entry+2],uvIndex=syntaxWords[entry+3];
    uint4 transformIndex;
    uint startIndex=0;
    [unroll]for(uint k=0;k<4;k++){
        transformIndex[k]=startIndex+syntaxWords[entry+4+k];
        startIndex+=syntaxWords[root+3+k];
    }
    uint active=0;
    [unroll]for(uint plane=0;plane<3;plane++){
        uint params=syntaxWords[p]|(syntaxWords[p+1]<<16);p+=2;
        jobs[256+3*ctu+plane]=int(params);
        if((params&0x7777u)!=0)active|=1u<<plane;
    }
    scheduleSao(ctu,active);
    // Gather the already validated half-edge strengths. Only the low
    // byte is meaningful. Invalid rows have already returned above.
    if(predictive()){
        uint tags=root+7+8*columns()+49*col;
        uint strengths=0;
        [unroll]for(uint e=0;e<16;e++)strengths|=syntaxWords[tags+e];
        strengths&=255;
        if(strengths!=0){
            uint dst;
            InterlockedAdd(workSize[61],1,dst);
            jobs[filterBase()+dst]=int(ctu|(strengths<<16));
        }
    }
    [loop]for(uint b=0;b<96;b++){
        uint loc=syntaxWords[p++];
        if(loc==65535)break;
        uint x=32*col+(loc&31),y=32*r+((loc>>5)&31);
        uint flags=syntaxWords[p++];
        uint c=flags&3,L=2+((flags>>2)&3),mode=(flags>>4)&63;
        bool coded=(flags&2048)!=0,inter=mode==35;
        uint sx=((x>>uint(c!=0))>>L)<<L,sy=((y>>uint(c!=0))>>L)<<L;
        uint pos=sx|(sy<<11)|((L-2)<<28)|(c<<30);
        if(!inter){
            uint dest;
            if(c==0){dest=yIndex++;}
            else{dest=(48+16*c)*columns()+uvIndex;if(c==2)uvIndex++;}
            uint edges=availableEdges(sx,sy,c,1u<<L,r,mode);
            jobs[blockIndex(r,dest)]=int(pos|(mode<<22)|edges|(flags&2048));
        }
        if(!coded)continue;
        // Track the occupied coefficient square during unpack. Descriptor
        // bits 24..26 hold log2(side), with zero for DC only.
        uint maxAxis=0;
        uint order=0;
        if(L<=(c!=0?2:3))order=(mode>=6&&mode<=14)?2:((mode>=22&&mode<=30)?1:0);
        uint side=1u<<(L-2);
        uint stride=wide()>>uint(c!=0),tuBase=sampleOffset(sx,sy,c);
        [loop]for(uint t=0;t<side*side;t++){
            uint g=syntaxWords[p++],mask=syntaxWords[p++];
            if(xe && mask==0){
                if(g==0)break;
                continue;
            }
            uint2 offset=4*scanCoord(g,side,order);
            uint origin=xe?tuBase+offset.y*stride+offset.x:sampleOffset(sx+offset.x,sy+offset.y,c);
            if(mask!=0)maxAxis|=offset.x|offset.y;
            // A lone group-local DC has neither a scan nor a second cursor.
            if(xe && mask==1){
                picture[origin]=pendingValue(int(syntaxWords[p++]<<16)>>16);
                if(g==0)break;
                continue;
            }
            // Xe: read independent levels from opposite ends of this
            // descending scan. Keep the two cursors local to this group.
            uint after=p+(xe?countbits(mask):0),tail=after;
            [loop]while(mask!=0){
                uint k=firstbithigh(mask);mask^=1u<<k;
                uint2 xy=coeffXY(k,order);
                maxAxis|=xy.x|xy.y;
                picture[origin+xy.y*stride+xy.x]=pendingValue(int(syntaxWords[p++]<<16)>>16);
                if(xe && mask!=0){
                    uint low=firstbitlow(mask);mask&=mask-1;
                    uint2 other=coeffXY(low,order);
                    maxAxis|=other.x|other.y;
                    tail--;
                    picture[origin+other.y*stride+other.x]=pendingValue(int(syntaxWords[tail]<<16)>>16);
                }
            }
            if(xe)p=after;
            if(g==0)break;
        }
        uint occupied=maxAxis==0?0:1+uint(firstbithigh(maxAxis));
        // Dynamic vector writes force FXC to unroll the whole syntax loop.
        uint index;
        if(L==2)index=transformIndex.x++;
        else if(L==3)index=transformIndex.y++;
        else if(L==4)index=transformIndex.z++;
        else index=transformIndex.w++;
        jobs[metaBase()+r*maxBlocks()+index]=int(pos|(((flags>>10)&1)<<22)|(uint(inter)<<23)|(occupied<<24));
    }
}

[numthreads(32,1,1)]
void cpuBlocks(uint3 id:SV_DispatchThreadID){unpackBlocks(id.x,id.y,false);}
[numthreads(16,1,1)]
void cpuBlocksXe(uint3 id:SV_DispatchThreadID){unpackBlocks(id.x,id.y,true);}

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
float4 bt709(float y,float2 uv){
    y=(y-16.0)/219.0;
    float2 chroma=(uv-128.0)/224.0;
    float u=chroma.x,v=chroma.y;
    return float4(saturate(float3(y+1.5748*v,y-0.187324*u-0.468124*v,y+1.8556*u)),1.0);
}
// Native 16x8 output covers 8x4 chroma plus one neighbour on each side.
// Store only a group's halo in shared memory. No extra image or conversion pass.
groupshared float2 uvTile[60];
[numthreads(16,8,1)]
void nativeDisplay(uint3 id:SV_DispatchThreadID,uint3 localId:SV_GroupThreadID,uint lane:SV_GroupIndex){
    if(lane<60){
        int2 origin=int2((id.xy-localId.xy)/2)-1;
        int2 xy=clamp(origin+int2(lane%10,lane/10),0,int2(wide()/2,stream[4]/2)-1);
        uvTile[lane]=float2(picture[sampleOffset(xy.x,xy.y,1)],picture[sampleOffset(xy.x,xy.y,2)]);
    }
    GroupMemoryBarrierWithGroupSync();
    if(id.x>=wide()||id.y>=stream[4])return;
    uint2 a=(localId.xy+1)>>1;
    uint k=a.y*10+a.x;
    float2 t=0.75-0.5*float2(localId.xy&1);
    float2 uv=lerp(lerp(uvTile[k],uvTile[k+1],t.x),lerp(uvTile[k+10],uvTile[k+11],t.x),t.y);
    outputRgb[id.xy]=report[stream[2]]!=0?bt709(float(picture[id.y*wide()+id.x]),uv):float4(0,0,0,1);
}
// For scale >= 1 an entire 16x8 group, including interpolation
// neighbours, fits in 17x9 Y and 10x6 UV. Clamp the source loads at
// the visible edge (not the padded CTU height). All lanes reach the barrier.
groupshared float tileY[153];
[numthreads(16,8,1)]
void upscaleDisplay(uint3 id:SV_DispatchThreadID,uint3 localId:SV_GroupThreadID,uint lane:SV_GroupIndex){
    uint w,h;
    outputRgb.GetDimensions(w,h);
    float2 src=float2(wide(),stream[4]),dst=float2(w,h);
    float scale=min(dst.x/src.x,dst.y/src.y);
    float2 margin=(dst-scale*src)*0.5;
    float2 first=(float2(id.xy-localId.xy)+0.5-margin)/scale;
    int2 yBase=int2(floor(first-0.5));
    int2 uvBase=int2(floor(first*0.5-0.5));
    [unroll]for(uint j=0;j<2;j++){
        uint i=lane+j*128;
        if(i<153){
            int2 at=clamp(yBase+int2(i%17,i/17),0,int2(src)-1);
            tileY[i]=float(picture[at.y*wide()+at.x]);
        }
    }
    if(lane<60){
        int2 at=clamp(uvBase+int2(lane%10,lane/10),0,int2(src*0.5)-1);
        uint area=wide()*highY();
        uint addr=area+at.y*(wide()/2)+at.x;
        uvTile[lane]=float2(picture[addr],picture[addr+area/4]);
    }
    GroupMemoryBarrierWithGroupSync();
    if(id.x>=w || id.y>=h)return;
    float2 pixel=(float2(id.xy)+0.5-margin)/scale;
    float4 rgba=float4(0,0,0,1);
    if(all(pixel>=0) && all(pixel<src) && report[stream[2]]!=0){
        float2 yPos=pixel-0.5,uvPos=pixel*0.5-0.5;
        int2 dY=int2(floor(yPos))-yBase,dUV=int2(floor(uvPos))-uvBase;
        // Floating-point rounding at integer boundaries can move a tap.
        [branch]if(all(dY>=0) && all(dY<int2(16,8)) && all(dUV>=0) && all(dUV<int2(9,5))){
            uint a=uint(dY.y*17+dY.x),b=uint(dUV.y*10+dUV.x);
            float2 f=frac(yPos),g=frac(uvPos);
            float y=lerp(lerp(tileY[a],tileY[a+1],f.x),lerp(tileY[a+17],tileY[a+18],f.x),f.y);
            float2 uv=lerp(lerp(uvTile[b],uvTile[b+1],g.x),lerp(uvTile[b+10],uvTile[b+11],g.x),g.y);
            rgba=bt709(y,uv);
        }else{
            rgba=bt709(planeValue(yPos,0),float2(planeValue(uvPos,1),planeValue(uvPos,2)));
        }
    }
    outputRgb[id.xy]=rgba;
}
// At scale >= 5/8 the 16x8 group spans at most 12x5.6 chroma
// intervals. Include both interpolation neighbours, even at padded edges.
groupshared float2 scaledUV[14*8];
[numthreads(16,8,1)]
void liveDisplay(uint3 id:SV_DispatchThreadID,uint3 localId:SV_GroupThreadID,uint lane:SV_GroupIndex){
    uint w,h;
    outputRgb.GetDimensions(w,h);
    float2 src=float2(wide(),stream[4]);
    float2 dst=float2(w,h);
    float scale=min(dst.x/src.x,dst.y/src.y);
    float2 pixel=(float2(id.xy)+0.5-(dst-scale*src)*0.5)/scale;
    bool tiled=scale>=0.625;
    float2 first=(float2(id.xy-localId.xy)+0.5-(dst-scale*src)*0.5)/scale;
    int2 origin=int2(floor(first*0.5-0.5));
    if(tiled && lane<112){
        int2 xy=clamp(origin+int2(lane%14,lane/14),0,int2(wide()/2,stream[4]/2)-1);
        scaledUV[lane]=float2(picture[sampleOffset(xy.x,xy.y,1)],picture[sampleOffset(xy.x,xy.y,2)]);
    }
    GroupMemoryBarrierWithGroupSync();
    if(id.x>=w || id.y>=h)return;
    float4 rgba=float4(0,0,0,1);
    if(all(pixel>=0) && all(pixel<src) && report[stream[2]]!=0){
        float2 uv=pixel*0.5-0.5;
        int2 delta=int2(floor(uv))-origin;
        float2 chroma;
        [branch]if(tiled && all(delta>=0) && all(delta<int2(13,7))){
            uint k=uint(delta.y*14+delta.x);
            float2 t=frac(uv);
            chroma=lerp(lerp(scaledUV[k],scaledUV[k+1],t.x),lerp(scaledUV[k+14],scaledUV[k+15],t.x),t.y);
        } else {
            chroma=float2(planeValue(uv,1),planeValue(uv,2));
        }
        rgba=bt709(planeValue(pixel-0.5,0),chroma);
    }
    outputRgb[id.xy]=rgba;
}
"#;

#[cfg(test)]
pub(super) const SAO_TEST: &str = r#"
// The scalar reference deliberately does not use either shared scratch
// array. Compare the entire synthetic picture, including untouched cells.
[numthreads(8,8,1)]
void scalarHaloTest(uint lane:SV_GroupIndex){
    uint packed=uint(jobs[fractionBase()]);
    uint2 base=uint2(packed&65528,packed>>16);
    int2 mv=unpackVector(uint(jobs[vectorAt(base.x,base.y)]));
    for(uint c=0;c<3;c++){
        uint shift=uint(c!=0),n=8>>shift,bits=2+shift;
        uint2 phase=uint2(mv)&((1u<<bits)-1);
        if(!all(phase!=0) || (packed&4)!=0)continue;
        uint width=(packed&2)!=0?2*n:n;
        int2 limit=int2(wide()>>shift,highY()>>shift)-1;
        [loop]for(uint p=lane;p<n*width;p+=64){
            uint2 xy=(base>>shift)+uint2(p%width,p/width);
            int2 origin=int2(xy)+(mv>>bits)-(int(n/2)-1);
            int sum=2048;
            [loop]for(uint y=0;y<n;y++){
                [loop]for(uint x=0;x<n;x++){
                    int2 at=clamp(origin+int2(x,y),0,limit);
                    sum+=int(priorFrame[sampleOffset(at.x,at.y,c)])*tap(c,phase.x,x)*tap(c,phase.y,y);
                }
            }
            reconstructMotion(sampleOffset(xy.x,xy.y,c),clamp(sum>>12,0,255),(packed&1)!=0);
        }
    }
}
[numthreads(1,1,1)]
void jobLayoutTest(){
    picture[0]=fractionBase();
    picture[1]=saoBase();
    picture[2]=filterBase();
    picture[3]=filterBase()+ctuCount();
}
// Synthetic row only. Write packed deltas outside the source row.
[numthreads(4,1,1)]
void scalarSaoTest(uint lane:SV_GroupIndex){
    uint x=lane*8;
    uint delta=0;
    [unroll]for(uint j=0;j<8;j++)
        delta|=(uint(correction(x+j,0,0,uint(jobs[0]),x+j))&15)<<(4*j);
    picture[32+lane]=delta;
}
[numthreads(4,1,1)]
void sharedSaoTest(uint lane:SV_GroupIndex){
    picture[32+lane]=horizontalSao(lane*8,lane*8,32,uint(jobs[0]));
}
[numthreads(32,1,1)]
void scalarStripeTest(uint lane:SV_GroupIndex){
    uint params=uint(jobs[0]),packed=0;
    [unroll]for(uint j=0;j<8;j++){
        uint x=uint(jobs[1])+stripeX(lane,j,saoStep(params>>16));
        uint y=uint(jobs[2])+8*(lane>>4)+j;
        packed|=(uint(correction(x,y,0,params,y*32+x))&15)<<(4*j);
    }
    AllMemoryBarrierWithGroupSync();
    picture[lane]=packed;
}
[numthreads(32,1,1)]
void cachedStripeTest(uint lane:SV_GroupIndex){
    uint packed=stripeDelta(lane,uint(jobs[1]),uint(jobs[2]),0,uint(jobs[0]));
    AllMemoryBarrierWithGroupSync();
    picture[lane]=packed;
}
"#;
