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
// Each CTU can describe 96 4x4 blocks.
bool predictive(){return stream[2]!=0;}
static uint rowId;
static uint2 blockCount;
// One bounded pair of lists per independent slice. No atomics per TU.
static uint4 codedCount;
RWBuffer<uint> workSize:register(u5);
uint chunkBase(){return edgeBase()+32*ctuCount();}
cbuffer WorkLimits:register(b0){uint4 limits[14];}
// Index counters and edge tags are the only jobs read before assignment.
// Descriptors, SAO parameters and vectors are overwritten by the producer.
[numthreads(128,1,1)]
void resetFrame(uint3 id:SV_DispatchThreadID){

    if(id.x<16*ctuCount())jobs[edgeBase()+id.x]=0;
    if(id.x<60)workSize[id.x]=(id.x==56 || id.x==58)?1:0;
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
void tagEdges(uint x,uint y,uint logN){
    uint n=1u<<logN;
    if(logN==2){
        markEdge(x,y,3);
        return;
    }
    [loop]for(uint i=0;i<n;i+=8){
        jobs[edgeAt(x,y+i)]|=65;
        jobs[edgeAt(x+i,y)]|=18;
    }
}
// An independent slice spans one CTU row. A zero tag indicates an
// unavailable neighbour (including intra). The cleared map also
// excludes future partitions. Skip flags are separate from vectors.
uint vectorAt(uint x,uint y){return edgeAt(x,y)+16*ctuCount();}
// One independent 32-pixel slice, at most 1920/8 cells across.
// Never resolve a candidate through a previous picture's device memory.
groupshared uint rowVectors[4*240];
groupshared uint rowTags[4*240];
// Nonzero only for a single motion partition spanning a complete CTU.
groupshared uint fullTags[60];
groupshared uint fractionStart;
groupshared uint rowValid;
uint rowCell(uint x,uint y){return ((y>>3)&3)*(wide()>>3)+(x>>3);}
int2 unpackVector(uint v){return int2(int(v<<16)>>16,int(v)>>16);}
uint packVector(int2 mv){return (uint(mv.x)&65535u)|(uint(mv.y)<<16);}
uint candidate(int x,int y){
    if(x<0 || x>=int(wide()) || y<0 || (y>>5)!=int(rowId))return 0x80008000u;
    return rowVectors[rowCell(uint(x),uint(y))];
}
uint spatialVector(int x,int y,int w,int h,uint idx,bool mergeMode,uint excluded){
    const uint none=0x80008000u;
    uint a1=candidate(x-1,y+h-1);
    [branch]if(mergeMode && idx==0 && excluded!=2 && a1!=none)return a1;
    uint a0=candidate(x-1,y+h);
    [branch]if(!mergeMode && idx==0 && (a0!=none || a1!=none))return a0!=none?a0:a1;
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
// Four disjoint indirect grids. One allocation per active row and size.
// At most 5760 transforms per row, 34 rows. Pack start/end/row in 13/13/6 bits.
uint chunkList(uint sizeId){return chunkBase()+sizeId*slices()*((maxBlocks()+63)/64);}
uint fractionBase(){return chunkList(4);}
uint saoBase(){return fractionBase()+16*ctuCount();}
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
// One prediction cell shares its vector across 8x8 Y and two 4x4 chroma tiles.
// The filter halo is 15x15 for Y and 7x7 for each chroma plane.
groupshared int refTile[323];
groupshared int horizontalTap[176];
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
// Only cells with a two-axis filter enter this grid.
[numthreads(8,8,1)]
void fractionalMotion(uint3 gid:SV_GroupID,uint lane:SV_GroupIndex){
    uint packed=uint(jobs[fractionBase()+gid.y]);
    // The aligned X coordinate leaves bit zero free for the skip flag.
    uint2 base=uint2(packed&65534,packed>>16);
    bool activeCell=jobs[80+(base.y>>5)]==0;
    int2 mv=unpackVector(uint(jobs[vectorAt(base.x,base.y)]));

    [unroll]for(uint c=0;c<3;c++){
        uint shift=uint(c!=0),bits=2+shift;
        uint n=8>>shift, stride=2*n-1;
        uint2 pos=base>>shift;
        uint2 phase=uint2(mv)&((1u<<bits)-1);
        int2 origin=int2(pos)+(mv>>bits);
        int2 limit=int2(wide()>>shift,highY()>>shift)-1;
        uint tile=c==0?0:(c==1?225:274);
        int bias=int(n/2)-1;
        if(activeCell && all(phase!=0)){
            [loop]for(uint j=lane;j<stride*stride;j+=64){
                int2 src=clamp(origin+int2(j%stride,j/stride)-bias,0,limit);
                refTile[tile+j]=int(priorFrame[sampleOffset(src.x,src.y,c)]);
            }
        }
    }
    GroupMemoryBarrierWithGroupSync();
    [unroll]for(uint c=0;c<3;c++){
        uint shift=uint(c!=0),n=8>>shift,stride=2*n-1;
        uint2 phase=uint2(mv)&((4u<<shift)-1);
        uint tile=c==0?0:(c==1?225:274);
        uint partial=c==0?0:(c==1?120:148);
        if(activeCell && all(phase!=0)){
            [loop]for(uint t=lane;t<n*stride;t+=64){
                uint addr=tile+(t/n)*stride+t%n;
                int sum=0;
                [loop]for(uint k=0;k<n;k++)sum+=refTile[addr+k]*tap(c,phase.x,k);
                horizontalTap[partial+t]=sum;
            }
        }
    }
    GroupMemoryBarrierWithGroupSync();
    [unroll]for(uint c=0;c<3;c++){
        uint shift=uint(c!=0),n=8>>shift;
        uint2 phase=uint2(mv)&((4u<<shift)-1);
        if(activeCell && all(phase!=0) && lane<n*n){
            uint partial=c==0?0:(c==1?120:148);
            uint2 xy=(base>>shift)+uint2(lane%n,lane/n);
            int acc=2048;
            [loop]for(uint i=0;i<n;i++)acc+=horizontalTap[partial+lane+i*n]*tap(c,phase.y,i);
            reconstructMotion(sampleOffset(xy.x,xy.y,c),clamp(acc>>12,0,255),(packed&1)!=0);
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
int predictSample(uint mode,int i,int j,int n,uint L,uint c,int dc,bool xe){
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
        bool shortEdge=mode==1 || mode==10 || mode==26;
        uint availTop=n<<(d&1),availLeft=n<<((d>>1)&1);
        // Split top and left edge loads across otherwise idle lanes for
        // small blocks. DC keeps its paired sum. The two chroma half-groups
        // still own disjoint banks and the same synchronization points.
        uint extent=shortEdge?n:2*n;
        [branch]if(xe && mode!=1 && extent*2<=lanes && x>0 && y>firstY){
            if(lane<extent*2){
                bool top=lane<extent;
                uint k=lane&(extent-1);
                uint tx=top?x+min(k,availTop-1):x-1;
                uint ty=top?y-1:y+min(k,availLeft-1);
                edgeData[edgeOffset+(top?65+k:63-k)]=int(picture[sampleOffset(tx,ty,c)]);
            }
            if(lane==0)edgeData[edgeOffset+64]=int(picture[sampleOffset(x-1,y-1,c)]);
        }else if(lane<extent){
            uint lastX=x-uint(x>0u);
            uint lastY=y-uint(y>firstY);
            uint topX=x+min(lane,availTop-1u);
            uint leftY=y+min(lane,availLeft-1u);
            // Edge substitution uses the nearest available sample.
            uint a=sampleOffset(y>firstY?topX:lastX,lastY,c);
            uint b=sampleOffset(lastX,x>0u?leftY:lastY,c);
            bool origin=x==0u && y==firstY;
            int topValue=origin?128:int(picture[a]);
            int leftValue=origin?128:int(picture[b]);
            edgeData[edgeOffset+65+lane]=topValue;
            edgeData[edgeOffset+63-lane]=leftValue;
            // Each participating lane folds one independent DC term
            // while loading its edges, before the existing barrier.
            if(mode==1)dcPairs[dcOffset+lane]=topValue+leftValue;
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
        [loop]for(uint t=lane;t<n*n;t+=lanes){
            uint dx=t&(n-1),dy=t>>L;
            uint loc=sampleOffset(x+dx,y+dy,c);
            int sampleYuv=predictSample(mode,int(dx),int(dy),int(n),L,c,dc,xe);
            [branch]if(coded)sampleYuv+=residualAt(loc);
            picture[loc]=uint(clamp(sampleYuv,0,255));
        }
        AllMemoryBarrierWithGroupSync();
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
// reserve only their own transform size, with a separate 32x32 Xe variant.
// A mirrored DCT output shares the even terms and negates the odd terms.
// Keep the DST and 4x4 blocks scalar to preserve their lane utilization.
#define INVERSE_KERNEL(NAME,L,lanes,SIZE,VSTAGE,DEQUANT) \
groupshared int VSTAGE[SIZE]; \
groupshared int DEQUANT[SIZE]; \
 \
[numthreads(lanes,1,1)] \
void NAME(uint3 id:SV_GroupID,uint tid:SV_GroupIndex){ \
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
    bool dcOnly=coded && freqLog==0 && !sine && !skip; \
 \
    [loop]for(uint j=lane;j<(coded?freq*freq:0);j+=stepSize){ \
        uint p=sampleOffset(x+(j&(freq-1)),y+(j>>freqLog),c); \
        int value=inverseQ(residualAt(p),gain,L); \
        if(dcOnly)value=(2048+64*((64+64*value)>>7))>>12; \
        DEQUANT[off+j]=value; \
    } \
    AllMemoryBarrierWithGroupSync(); \
    /* Fuse the two innermost butterfly levels in registers. */  \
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
        VSTAGE[dest]=dc+b+odd0; \
        VSTAGE[dest+inc]=dc-b+odd1; \
        VSTAGE[dest+2*inc]=dc-b-odd1; \
        VSTAGE[dest+3*inc]=dc+b-odd0; \
    } \
    if(L>=3){GroupMemoryBarrierWithGroupSync();} \
    /* Expand the nested even transforms from size 2 through N/2. */ \
    /* Mirrored outputs share the unrounded even term. */ \
    [unroll]for(uint level=3;level<(L>=3?L:1);level++){ \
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
    /* Fuse the two innermost butterfly levels in registers. */  \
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
        DEQUANT[dest]=dc+b+odd0; \
        DEQUANT[dest+inc]=dc-b+odd1; \
        DEQUANT[dest+2*inc]=dc-b-odd1; \
        DEQUANT[dest+3*inc]=dc+b-odd0; \
    } \
    if(L>=3){GroupMemoryBarrierWithGroupSync();} \
    /* Expand the nested even transforms from size 2 through N/2. */ \
    /* Mirrored outputs share the unrounded even term. */ \
    [unroll]for(uint level=3;level<(L>=3?L:1);level++){ \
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
// Pack U and V vertically next to Y. All widths are multiples of 128.
uint filterPlane(inout uint x,inout uint y){
    if(x<wide())return 0;
    x-=wide();
    if(y<highY()/2)return 1;
    y-=highY()/2;
    return 2;
}
void deblock(uint3 id,bool verticalEdge){
    uint x=id.x*(verticalEdge?8:4),y=id.y*(verticalEdge?4:8);
    uint c=filterPlane(x,y);
    uint factor=uint(c!=0);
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
[numthreads(8,8,1)]
void movieVertical(uint3 id:SV_DispatchThreadID){deblock(id,true);}
[numthreads(8,8,1)]
void movieHorizontal(uint3 id:SV_DispatchThreadID){deblock(id,false);}

// Reuse the now-dead descriptor storage for signed 4-bit SAO corrections.
// Separate classification from application so all neighbours are original.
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
    uint entry=(params>>(which*4))&15;
    return (entry&8)!=0?-int(entry&7):int(entry);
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
[numthreads(32,1,1)]
void movieClassify(uint3 gid:SV_GroupID,uint lane:SV_GroupIndex){
    uint x,y,c,ctu;
    uint loc=saoLocation(gid.y,lane,x,y,c,ctu);
    uint params=uint(jobs[256+ctu*3+c]);
    uint packedDelta=0;
    [unroll]for(uint j=0;j<8;j++)packedDelta|=(uint(correction(x+j,y,c,params,loc+j))&15)<<(4*j);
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
        [unroll]for(uint i=0;i<8;i++){
            int d=(v<<(28-4*i))>>28;
            if(d!=0)picture[startPos+i]=uint(clamp(int(picture[startPos+i])+d,0,255));
        }
    }
}

// R16_UINT dynamic upload. Every row has an independent bounded slab.
// Prefix counts let separate CTUs populate the same ordered descriptor lists.
Buffer<uint> syntaxWords:register(t1);
uint slab(uint row){return row*columns()*2048;}
uint motionInfo(bool xe){
    if(predictive()&&report[stream[1]]!=0x80000000u)return 100;
    uint root=slab(rowId);
    blockCount=uint2(syntaxWords[root],syntaxWords[root+1]);
    codedCount=uint4(syntaxWords[root+3],syntaxWords[root+4],syntaxWords[root+5],syntaxWords[root+6]);
    if(blockCount.x>64*columns() || blockCount.y>16*columns() ||
       codedCount.x+codedCount.y+codedCount.z+codedCount.w>maxBlocks())return 93;
    // Bound every list independently before allocating indirect records.
    if(any(codedCount>columns()*uint4(96,24,6,1)))return 93;
    if(!predictive())return 0;
    uint emitted=0;
    uint p=root+7+columns()*8;
    uint previousRight=0x80008000u;
    [loop]for(uint col=0;col<columns();col++){
        // Keep A1 in the producer lane, including the unavailable case
        // when an intra block occupies the lower right of this CTU.
        uint nextRight=0x80008000u;
        [loop]for(uint j=0;j<=16;j++){
            uint token=syntaxWords[p++];
            if(token==65535)break;
            if(j==16)return 102;
            uint x=col*32+(token&3)*8,y=rowId*32+((token>>2)&3)*8;
            uint w=8+((token>>4)&3)*8,h=8+((token>>6)&3)*8;
            if(x+w>32*(col+1)||y+h>32*(rowId+1))return 102;
            bool merge=(token&8192)!=0;
            uint idx=(token>>8)&7,excluded=(token>>11)&3;
            int2 diff=0;
            if(!merge){
                diff=unpackVector(syntaxWords[p]|(syntaxWords[p+1]<<16));p+=2;
            }
            // A full-height partition touches both slice boundaries. Its only possible
            // spatial candidate is A1, the bottom-right cell on the left.
            bool whole=j==0 && w==32 && h==32;
            uint predictor;
            [branch]if(h==32){
                uint left=x==col*32?previousRight:candidate(int(x)-1,int(y)+31);
                predictor=idx==0 && left!=0x80008000u && (!merge || excluded!=2)?left:0;
            }else predictor=spatialVector(x,y,w,h,idx,merge,excluded);
            uint mv=merge?predictor:packVector(unpackVector(predictor)+diff);
            if(mv==0x80008000u)return 102;
            bool filtered=all((uint2(unpackVector(mv))&7)!=0);
            if(filtered && emitted+((w*h)>>6)>16*columns())return 102;
            uint tag=(token&16384)!=0?8192:4096;
            [branch]if(whole){
                if(syntaxWords[p++]!=65535)return 102;
                // Later CTUs can only query this CTU's rightmost column.
                // Expand all 16 cells cooperatively after the row barrier.
                uint right=col*4+3;
                [unroll]for(uint k=0;k<4;k++)rowVectors[right+k*(wide()>>3)]=mv;
                nextRight=mv;
                fullTags[col]=tag|(filtered?emitted+1:0);
                if(filtered)emitted+=16;
                break;
            }
            if(x+w==32*(col+1) && y+h==32*(rowId+1))nextRight=mv;
            [loop]for(uint py=y;py<y+h;py+=8){
                [loop]for(uint px=x;px<x+w;px+=8){
                    uint cell=rowCell(px,py);
                    rowVectors[cell]=mv;
                    rowTags[cell]=tag|(filtered?emitted+1:0);
                    if(filtered)emitted++;
                }
            }
        }
        if(xe)previousRight=nextRight;
        else if(fullTags[col]==0)previousRight=rowVectors[3*(wide()>>3)+4*col+3];
        else previousRight=nextRight;
    }
    // Reserve all two-axis interpolation records with one atomic per row.
    uint offset=0;
    if(emitted!=0)InterlockedAdd(workSize[17],emitted,offset);
    fractionStart=offset;
    return 0;
}
// One ordered AMVP/merge walk per row. Only the producer accesses
// rowTags for valid entries until the second group barrier.
void cpuRowsImpl(uint3 id,uint lane,bool xe){
    rowId=id.x;
    uint cells=16*columns();
    [loop]for(uint col=lane;col<columns();col+=32)fullTags[col]=0;
    [loop]for(uint i=lane;i<cells;i+=32)rowVectors[i]=0x80008000u;
    GroupMemoryBarrierWithGroupSync();
    if(lane==0){
        blockCount=0;codedCount=0;
        jobs[208+rowId]=int(syntaxWords[slab(rowId)+2]);
        uint code=motionInfo(xe);
        rowValid=uint(code==0);
        scheduleRow(code);
    }
    GroupMemoryBarrierWithGroupSync();
    if(!predictive() || rowValid==0)return;
    // Iterate in scanlines: no per-cell division by the picture stride.
    uint stride=wide()>>3;
    [loop]for(uint x=lane;x<stride;x+=32){
        uint col=x>>2;
        uint full=fullTags[col];
        [unroll]for(uint y=0;y<4;y++){
            uint i=y*stride+x;
            uint mv=rowVectors[full!=0?4*col+3:i];
            if(mv==0x80008000u)continue;
            uint cell=rowId*cells+i;
            uint tag=full!=0?full:rowTags[i];
            jobs[edgeBase()+cell]=int(tag&0x3000u);
            jobs[edgeBase()+16*ctuCount()+cell]=int(mv);
            if((tag&4095)!=0){
                uint dst=fractionStart+(tag&4095)-1;
                if(full!=0)dst+=4*y+(x&3);
                jobs[fractionBase()+dst]=int(((tag>>13)&1)|(x<<3)|((rowId*32+8*y)<<16));
            }
        }
    }
}
[numthreads(32,1,1)]
void cpuRows(uint3 id:SV_GroupID,uint lane:SV_GroupIndex){cpuRowsImpl(id,lane,false);}
[numthreads(32,1,1)]
void cpuRowsXe(uint3 id:SV_GroupID,uint lane:SV_GroupIndex){cpuRowsImpl(id,lane,true);}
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
    uint p=root+syntaxWords[entry]+(syntaxWords[entry+1]<<16);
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
        if(!inter){
            uint dest;
            if(c==0){dest=yIndex++;}
            else{dest=(48+16*c)*columns()+uvIndex;if(c==2)uvIndex++;}
            uint edges=availableEdges(sx,sy,c,1u<<L,r,mode);
            jobs[blockIndex(r,dest)]=int(pos|(mode<<22)|edges|(flags&2048));
        }
        if(c==0){
            tagEdges(sx,sy,L);
            if(inter&&coded){
                if(L==2)markEdge(sx,sy,4);
                else [loop]for(uint dy=0;dy<(1u<<L);dy+=8)
                    [loop]for(uint dx=0;dx<(1u<<L);dx+=8)jobs[edgeAt(sx+dx,sy+dy)]|=2340;
            }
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
