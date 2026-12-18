pub(super) const SOURCE: &str = r#"
// Shader Model 5. All input here is isolated diagnostic data.
// A wave processes independent IDR slices. No cross-lane CABAC state.
StructuredBuffer<uint> stream : register(t0);
RWStructuredBuffer<int> jobs : register(u0);
RWStructuredBuffer<uint> picture : register(u1);
static uint baseWord, lengthBytes, cursor, cached, bitsLeft, zeros, failed;
uint octet(uint p) {
    if (p>=lengthBytes) {failed=1;return 0;}
    return (stream[baseWord+(p>>2)] >> (8*(p&3)))&255;
}
uint bitIn(){
    if(bitsLeft==0){
        cached=octet(cursor++);
        if(zeros==2 && cached==3){
            cached=octet(cursor++);
            if(cached>3) failed=1;
            zeros=0;
        }
        zeros=(cached==0)?zeros+1:0;
        bitsLeft=8;
    }
    bitsLeft--;
    return (cached>>bitsLeft)&1;
}
uint take(uint n){
    uint v=0;
    [loop] for(uint j=0;j<n;j++){v=(v<<1)|bitIn();}
    return v;
}
uint ue(){
    uint n=0;
    [loop] while(n<16){if(bitIn()!=0)break;n++;}
    if(n>=16){failed=1;return 0;}
    return (1u<<n)-1+take(n);
}
int se(){
    uint x=ue();
    return (x&1)!=0?int((x+1)>>1):-int(x>>1);
}
void start(uint pos){cursor=pos;bitsLeft=0;zeros=0;}
// ITU-T H.265 section 9.3. Four rangeTabLPS columns in each word.
static const uint lps[64]={0xf0d0b080u,0xe3c5a780u,0xd8bb9e80u,0xcdb2967bu,0xc3a98e74u,0xb9a0876fu,0xaf988069u,0xa6907a64u,0x9e89745fu,0x96826e5au,0x8e7b6855u,0x87756351u,0x806f5e4du,0x7a695949u,0x74645545u,0x6e5f5042u,0x685a4c3eu,0x6356483bu,0x5e514538u,0x594d4135u,0x55493e33u,0x50453b30u,0x4c42382eu,0x483f352bu,0x453b3229u,0x41383027u,0x3e362d25u,0x3b332b23u,0x38302921u,0x352e2720u,0x322b251eu,0x3029231du,0x2d27211bu,0x2b251f1au,0x29231e18u,0x27211c17u,0x25201b16u,0x231e1a15u,0x211d1814u,0x1f1b1713u,0x1e1a1612u,0x1c191511u,0x1b171410u,0x1916130fu,0x1815120eu,0x1714110eu,0x1613100du,0x15120f0cu,0x14110e0cu,0x13100e0bu,0x120f0d0bu,0x110f0c0au,0x100e0c0au,0x0f0d0b09u,0x0e0c0b09u,0x0e0c0a08u,0x0d0b0908u,0x0c0b0907u,0x0c0a0907u,0x0b0a0807u,0x0b090806u,0x0a090706u,0x09080706u,0x02020202u};
static const uint nextLps[64]={0,0,1,2,2,4,4,5,6,7,8,9,9,11,11,12,13,13,15,15,16,16,18,18,19,19,21,21,22,22,23,24,24,25,26,26,27,27,28,29,29,30,30,30,31,32,32,33,33,33,34,34,35,35,35,36,36,36,37,37,37,38,38,63};
static int qp;
static uint span, offset;
uint initial(int init){
    int pre=clamp((((init/16*5-45)*qp)>>4)+8*(init%16)-16,1,126);
    return pre>=64 ? uint(pre-64)+64 : uint(63-pre);
}
uint decision(inout uint ctx){
    uint state=ctx&63;
    uint m=ctx>>6;
    uint q=(span>>6)&3;
    uint r=(lps[state]>>(8*q))&255;
    span-=r;
    uint b=m;
    if(offset>=span){
        offset-=span;span=r;
        b^=1;
        if(state==0)m^=1;
        state=nextLps[state];
    }else state=min(state+1,62u);
    ctx=(m<<6)|state;
    if(span<256){
        // A renormalization consumes at most seven bits. Drain the cached
        // RBSP byte first, including across an emulation-prevention byte.
        uint shift=8-firstbithigh(span);
        uint avail=min(bitsLeft,shift);
        bitsLeft-=avail;
        span<<=shift;
        offset=(offset<<avail)|((cached>>bitsLeft)&((1u<<avail)-1));
        uint rest=shift-avail;
        if(rest!=0){
            offset=(offset<<1)|bitIn();
            rest--;
            bitsLeft-=rest;
            offset=(offset<<rest)|((cached>>bitsLeft)&((1u<<rest)-1));
        }
    }
    return b;
}
uint once(int init){uint c=initial(init);return decision(c);}
uint bypass(){
    offset=(offset<<1)|bitIn();
    if(offset<span)return 0;
    offset-=span;return 1;
}
int remainder(uint rice){
    uint prefix=0;
    [loop] while(prefix<18){if(bypass()==0)break;prefix++;}
    if(prefix==18){failed=2;return 0;}
    uint n=rice+(prefix>3?prefix-3:0);
    uint v=prefix<3?prefix:2+(1u<<(prefix-3));
    uint suffix=0;
    [loop]for(uint i=0;i<n;i++)suffix=(suffix<<1)|bypass();
    return int((v<<rice)+suffix);
}
static uint lx,ly,g1,g2;
int chromaDC(){
    uint x=decision(lx);
    uint y=decision(ly);
    if((x|y)!=0){failed=3;return 0;}
    int level=1;
    if(decision(g1)!=0)level=2+int(decision(g2));
    uint neg=bypass();
    if(level==3)level+=remainder(0);
    return neg!=0?-level:level;
}
// DC plus the first horizontal or vertical AC coefficient. Stop on any
// unsupported significance map rather than reconstructing a partial picture.
int3 luma(){
    uint cx=initial(111),cy=cx;
    uint x=decision(cx);
    if(x!=0){if(decision(cx)!=0){failed=4;return 0;}}
    uint y=decision(cy);
    if(y!=0){if(decision(cy)!=0 || x!=0){failed=4;return 0;}}
    if(x!=0){if(once(125)!=0){failed=4;return 0;}}
    bool dc=false;
    if(x+y!=0)dc=once(111)!=0;
    int a=1+int(once(92));
    int b=0;
    if(dc)b=1+int(once(a==2?140:137));
    if(a==2)a+=int(once(138));
    else if(b==2)b+=int(once(138));
    uint sa=bypass(),sb=0;
    if(dc)sb=bypass();
    if(a==3)a+=remainder(0);
    if((a>1 && b==2) || b==3)b+=remainder(a>3?1:0);
    if(sa!=0)a=-a;
    if(sb!=0)b=-b;
    return int3(x+y==0?a:b,x!=0?a:0,y!=0?a:0);
}

// Return a stage code to the verifier. Only the single-CTU test subset
// enters the arithmetic decoder. No untrusted packets from a session.
uint parse(uint dst){
    uint sps=0,pps=0,vcl=0,scan=0;
    [loop] for(uint j=0;j<lengthBytes;j++){
        scan=(scan<<8)|octet(j);
        if((scan&0xffffff)==1){
            uint nal=octet(j+1)>>1;
            if(nal==33)sps=j+3;
            if(nal==34)pps=j+3;
            if(nal==19 || nal==20)vcl=j+3;
        }
    }
    if(sps==0 || pps<=sps || vcl<=pps)return 10;
    start(sps);
    if((take(8)&14)!=0)return 11;
    take(32);take(32);take(32);
    if(ue()!=0)return 12;
    uint cf=ue();
    if(cf!=1 && cf!=3)return 13;
    if(cf==3){if(bitIn()!=0)return 13;}
    if(ue()!=32)return 14;
    if(ue()!=32)return 14;
    if(bitIn()!=0)return 14;
    uint depth=8+ue();
    if(depth!=8 && depth!=10)return 15;
    if(ue()+8!=depth)return 15;
    ue();bitIn();ue();ue();ue();
    if(ue()!=0)return 16;
    if(ue()!=2)return 16;
    if(ue()!=0)return 16;
    if(ue()!=3)return 16;
    ue();
    if(ue()!=0)return 16;
    if(take(4)!=0)return 16;
    start(pps);
    if(ue()!=0)return 17;
    if(ue()!=0)return 17;
    if(take(7)!=0)return 17;
    ue();ue();
    int baseQ=26+se();
    if(take(3)!=0)return 17;
    int cbQ=se();
    int crQ=se();
    if(take(6)!=0)return 17;
    bitIn();
    if(take(3)!=5)return 17;
    start(vcl);
    if(bitIn()!=1)return 18;
    bitIn();
    if(ue()!=0)return 18;
    if(ue()!=2)return 18;
    qp=baseQ+se();
    if(qp<0 || qp>29 || abs(cbQ)>12 || abs(crQ)>12)return 19;
    if(bitIn()!=1)return 20;
    if(take(bitsLeft)!=0)return 20;
    if(failed!=0)return 21;
    span=510; offset=take(9);
    if(offset>=span)return 22;
    if(once(139)!=0)return 23;
    if(once(184)==0)return 24;
    if(bypass()!=0){bypass();}
    if(once(63)!=0){bypass();bypass();}
    uint flags=initial(94);
    uint cb=decision(flags);
    uint cr=decision(flags);
    uint y=once(141);
    int3 coeff=0;
    if(y!=0)coeff=luma();
    lx=initial(108);ly=lx;g1=initial(179);g2=initial(152);
    int u=0,v=0;
    if(cb!=0)u=chromaDC();
    if(cr!=0)v=chromaDC();
    if(failed!=0)return failed;
    if(offset<span-2 || offset>=span)return 25;
    if(cf==1 && max(qp+cbQ,qp+crQ)>29)return 26;
    jobs[dst+1]=int(depth);jobs[dst+2]=int(cf);jobs[dst+3]=qp;
    jobs[dst+4]=coeff.x;jobs[dst+5]=coeff.y;jobs[dst+6]=coeff.z;
    jobs[dst+7]=u;jobs[dst+8]=v;jobs[dst+9]=cbQ;jobs[dst+10]=crQ;
    return 0;
}
[numthreads(GROUP_LANES,1,1)]
void entropy(uint3 pos:SV_DispatchThreadID){
    baseWord=pos.x*64+1;
    lengthBytes=min(stream[baseWord-1],252u);
    failed=0;
    uint dst=pos.x*11;
    uint result=parse(dst);
    jobs[dst]=int(result);
}
static const int scaleQ[6]={40,45,51,57,64,72};
static const int cosine[16]={90,90,88,85,82,78,73,67,61,54,46,38,31,22,13,4};
int ac(int pos){return pos<16?cosine[pos]:-cosine[31-pos];}
int inverseQ(int level,int q,int depth,int logSize){
    int step=max(0,q+6*(depth-8));
    int shift=depth+logSize-5;
    int scaled=level*scaleQ[step%6]*(16<<(step/6));
    return clamp((scaled+(1<<(shift-1)))>>shift,-32768,32767);
}
int sampleValue(int vertical,int horizontal,int shift,int depth){
    int res=(vertical*64+horizontal+(1<<(shift-1)))>>shift;
    return clamp((1<<(depth-1))+res,0,(1<<depth)-1);
}
[numthreads(GROUP_X,GROUP_Y,1)]
void reconstruct(uint3 pos:SV_DispatchThreadID){
    uint d=pos.z*11;
    uint p=pos.z*1024+pos.y*32+pos.x;
    if(jobs[d]!=0){picture[p]=0xc0000000u|uint(jobs[d]);return;}
    int depth=jobs[d+1];
    int sizeC=jobs[d+2]==1?4:5;
    int q=jobs[d+3];
    int dc=inverseQ(jobs[d+4],q,depth,5);
    int h=inverseQ(jobs[d+5],q,depth,5);
    int v=inverseQ(jobs[d+6],q,depth,5);
    int u=inverseQ(jobs[d+7],q+jobs[d+9],depth,sizeC);
    int r=inverseQ(jobs[d+8],q+jobs[d+10],depth,sizeC);
    int y=sampleValue((dc*64+v*ac(pos.y)+64)>>7,((h+1)>>1)*ac(pos.x),20-depth,depth);
    int cb=sampleValue((u+1)>>1,0,20-depth,depth);
    int cr=sampleValue((r+1)>>1,0,20-depth,depth);
    picture[p]=uint(y|(cb<<10)|(cr<<20));
}

RWStructuredBuffer<uint> report : register(u2);
// Golden values obtained by an independent decoder. Only this diagnostic
// pass knows these values. The entropy and reconstruction passes never do.
static const uint ramp[32]={131,131,131,131,131,131,130,130,130,130,129,129,129,128,128,128,127,127,127,126,126,126,125,125,125,124,124,124,124,124,124,124};
static const uint3 golden[6]={uint3(81,90,240),uint3(943,513,513),uint3(41,240,110),uint3(16,128,128),uint3(327,362,963),uint3(164,963,440)};
[numthreads(32,1,1)]
void verify(uint3 id:SV_DispatchThreadID){
    uint n=id.x;
    uint variant=n%8;
    uint errors=0;
    uint3 refValue=golden[min(variant,5u)];
    [loop] for(uint j=0;j<1024;j++){
        uint value=picture[n*1024+j];
        if(variant==6)refValue=uint3(ramp[j%32],128,128);
        uint expect=refValue.x|(refValue.y<<10)|(refValue.z<<20);
        if(variant==7)expect=0xc000000au;
        if(value!=expect)errors++;
    }
    report[n]=0x80000000u|(uint(jobs[n*11])<<16)|errors;
}
// Constrained NVENC IP streams. Each lane owns its own CABAC state and
// consumes one independent slice. No reference data crosses the CPU.
static uint cols, rows, depthNV, chromaNV, cropNV;
static int uOff, vOff;

// The two slices advance independently. Each saves its Annex B cursor,
// parameter sets and status between picture dispatches. A failed slice
// stays failed until a new probe starts with cleared state.
uint locateNV(uint lane,uint frameNo,uint state,out uint sp,out uint pp,out uint sl){
    uint scan=0,count=0,boundary=lengthBytes;
    sp=uint(jobs[state+2]); pp=uint(jobs[state+3]); sl=0;
    bool packet=(stream[3]&1024)!=0;
    uint begin=packet?0:uint(jobs[state+1]);
    jobs[state+1]=int(lengthBytes);
    [loop] for(uint j=begin;j<lengthBytes;j++){
        scan=(scan<<8)|octet(j);
        if((scan&0xffffff)!=1)continue;
        if(sl!=0 && boundary==lengthBytes)boundary=j-2;
        uint nal=octet(j+1)>>1;
        if(count==2){
            if(nal<=31){
                if(packet)return 32;
                jobs[state+1]=int(j-2);
                break;
            }
            continue;
        }
        if(frameNo==0 && nal==33)sp=j+3;
        if(frameNo==0 && nal==34)pp=j+3;
        if(nal<=31){
            if(nal!=(frameNo==0?19u:1u))return 31;
            if(count==lane)sl=j+3;
            count++;
        }
    }
    jobs[state+2]=int(sp);jobs[state+3]=int(pp);
    lengthBytes=boundary;
    return (count==2 && sp>0 && pp>sp && (sl>pp || (packet && frameNo!=0 && sl>0)) && sl<boundary)?0:32;
}
uint configNV(uint sp,uint pp){
    start(sp);
    if((take(8)&14)!=0)return 33;
    take(32);take(32);take(32);
    if(ue()!=0)return 34;
    chromaNV=ue();
    if(chromaNV==3){if(bitIn()!=0)return 35;}
    else if(chromaNV!=1)return 35;
    uint w=ue();
    uint h=ue();
    cropNV=0;
    if(bitIn()!=0){
        if(ue()!=0)return 36;
        if(ue()!=0)return 36;
        if(ue()!=0)return 36;
        cropNV=ue()*(chromaNV==1?2:1);
    }
    // Output allocation bounds are supplied separately from slice metadata.
    if(w<32 || h<64 || w!=stream[1] || h!=stream[2]+cropNV || cropNV>=32 || (w&31)!=0 || (h&31)!=0)return 36;
    cols=w>>5; rows=h>>5;
    depthNV=8+ue();
    if(depthNV!=8 && depthNV!=10)return 37;
    if(8+ue()!=depthNV)return 37;
    if(ue()!=4)return 38;
    bitIn();ue();ue();ue();
    if(ue()!=1)return 39;
    if(ue()!=1)return 39;
    if(ue()!=0)return 39;
    if(ue()!=3)return 39;
    ue();
    if(ue()!=3)return 39;
    if(take(4)!=6)return 40;
    if(ue()!=1)return 41;
    if(ue()!=4)return 41;
    if(ue()!=0)return 41;
    if(take(8)!=255)return 41;
    if(take(3)!=0)return 41;
    start(pp);
    if(ue()!=0)return 42;
    if(ue()!=0)return 42;
    if(take(7)!=1)return 42;
    if(ue()!=3)return 42;
    if(ue()!=0)return 42;
    if(se()!=0)return 42;
    bitIn();bitIn();
    if(bitIn()!=1)return 42;
    if(ue()!=0)return 42;
    uOff=se();vOff=se();
    if(abs(uOff)>12 || abs(vOff)>12)return 42;
    if(take(10)!=12)return 42;
    if(se()!=0)return 42;
    if(se()!=0)return 42;
    if(take(2)!=0)return 42;
    ue();
    if(take(2)!=0)return 42;
    return failed;
}
uint headerNV(uint sl,uint lane,uint frameNo){
    start(sl);
    bool inter=frameNo!=0;
    uint first=bitIn();
    if(first!=1-(lane&1))return 43;
    if(!inter)bitIn();
    if(ue()!=0)return 43;
    if(first==0){
        uint n=cols*rows;
        if(take(firstbithigh(n-1)+1)!=cols*(rows/2))return 44;
    }
    if(ue()!=(inter?1:2))return 45;
    if(inter){
        // NVENC grows its short-term list until it can reuse SPS RPS 0.
        // Skip and zero-motion merge index 0 always use the latest picture.
        if(take(8)!=(frameNo&255))return 46;
        if(bitIn()==0){
            if(bitIn()!=0)return 46;
            uint refs=ue();
            if(refs!=min(frameNo,4u))return 46;
            if(ue()!=0)return 46;
            [loop]for(uint r=0;r<refs;r++){
                if(take(2)!=3)return 46;
            }
        }else if(frameNo<4)return 46;
    }
    if(take(2)!=3)return 47;
    if(inter){
        if(bitIn()!=0){
            if(ue()!=min(frameNo,4u)-1)return 48;
        }else if(frameNo<4)return 48;
        if(bitIn()!=0)return 48;
        if(ue()!=0)return 48;
    }
    qp=26+se();
    if(qp<0 || qp>31 || max(qp+uOff,qp+vOff)>31)return 49;
    if(take(2)!=3)return 50;
    if(take(bitsLeft)!=0)return 50;
    span=510; offset=take(9);
    return offset>=510?51:failed;
}
int dcNV(inout uint x,inout uint y,inout uint gt1,inout uint gt2){
    uint lastX=decision(x);
    uint lastY=decision(y);
    if((lastX|lastY)!=0){failed=52;return 0;}
    int level=1;
    if(decision(gt1)!=0)level=2+int(decision(gt2));
    uint neg=bypass();
    if(level==3)level+=remainder(0);
    if(level>32767)failed=53;
    return neg!=0?-level:level;
}
bool endNV(){
    span-=2;
    if(offset>=span)return true;
    if(span<256){span*=2;offset=2*offset+bitIn();}
    return false;
}
// Inverse quantization of a block with only its DC coefficient present.
int3 flatResidual(int3 levels,int depth,int cf,int q,int cb,int cr){
    int c=cf==1?4:5;
    int u=q+cb,v=q+cr;
    if(cf==1){
        if(u>=30)u--;
        if(v>=30)v--;
    }
    int3 dc=int3(inverseQ(levels.x,q,depth,5),inverseQ(levels.y,u,depth,c),
                 inverseQ(levels.z,v,depth,c));
    return ((((dc+1)>>1)*64)+(1<<(19-depth)))>>(20-depth);
}
int3 unpackNV(uint packedValue){
    return int3(packedValue&1023,(packedValue>>10)&1023,(packedValue>>20)&1023);
}
// One word per flat CTU holds its predictor and mode. Mode codes
// 0/1/2 denote planar, DC and vertical. Missing neighbours default to DC.
uint modeNV(uint leftMode,uint mpmIdx){
    return leftMode==2 ? 2-mpmIdx : mpmIdx;
}
uint predictNV(uint n,uint columnIndex,uint addr,uint mpmIdx,int3 delta,out uint result){
    result=0;
    uint l=0x40000000u,t=l;
    bool left=columnIndex!=0,up=n>=cols;
    if(left)l=uint(jobs[addr-1]);
    if(up)t=uint(jobs[addr-cols]);
    // Each prediction unit spans one CTU. H.265 8.4.2 substitutes DC
    // for the above mode across that boundary, but keeps its samples.
    // Left planar or DC yields {planar, DC, vertical}. A vertical left
    // neighbour reverses this list.
    uint mode=modeNV(l>>30,mpmIdx);
    int3 pred=1<<(depthNV-1);
    if(left)pred=unpackNV(l);
    if(up) {
        if(left && mode!=2 && any(pred!=unpackNV(t)))return 69;
        pred=unpackNV(t);
        if(mode==0 && left){
            // A different corner changes the filtered planar references.
            if(any(pred!=unpackNV(uint(jobs[addr-cols-1]))))return 72;
        }
        if(mode==0 && columnIndex+1<cols){
            if(any(pred!=unpackNV(uint(jobs[addr-cols+1]))))return 70;
        }
    }
    int3 p=clamp(pred+delta,0,int((1u<<depthNV)-1));
    result=uint(p.x|(p.y<<10)|(p.z<<20))|(mode<<30);
    return 0;
}
// Per-CTU reference map for integer motion. Each coordinate has two
// possible homes. A skipped block keeps its slot; a moved block writes
// only its new samples to the other slot. All reads see the prior map.
uint slotNV(uint word){return (word>>30)&1;}
uint previousNV(uint word){return (word>>29)&1;}
int2 vectorNV(uint word){
    return int2(int(word<<19)>>19,int(word<<6)>>19);
}
uint packMotion(int2 mv,uint prior,bool skip,bool replace){
    return (uint(mv.x)&8191)|((uint(mv.y)&8191)<<13)|(prior<<29)
          |((prior^uint(replace))<<30)|(uint(skip)<<31);
}
int motionPart(uint present,uint aboveOne){
    if(present==0)return 0;
    uint value=1;
    if(aboveOne!=0){
        uint k=1;
        [loop]while(k<=14){if(bypass()==0)break;k++;}
        if(k>14){failed=73;return 0;}
        value=1;
        [loop]for(uint j=0;j<k;j++)value=(value<<1)|bypass();
    }
    return bypass()!=0?-int(value):int(value);
}
// Spatial merge with one usable reference, no temporal MVP or B pictures.
// Only complete 32x32 prediction units enter this path.
int2 spatialNV(uint addr,bool left,bool up,bool right,uint idx){
    int2 a=0,b=0;
    uint count=0;
    if(left){
        a=vectorNV(uint(jobs[addr-1]));
        if(idx==count++)return a;
    }
    if(up){
        b=vectorNV(uint(jobs[addr-cols]));
        if(!left || any(b!=a)){if(idx==count++)return b;}
        if(right){
            int2 c=vectorNV(uint(jobs[addr-cols+1]));
            if(any(c!=b)){if(idx==count++)return c;}
        }
        if(left){
            int2 corner=vectorNV(uint(jobs[addr-cols-1]));
            if(any(corner!=a) && any(corner!=b)){if(idx==count++)return corner;}
        }
    }
    // First padding candidate has L0 index zero. Later indices may
    // require older reference pictures.
    if(idx!=count)failed=74;
    return int2(0,0);
}
uint blocksNV(uint dst,uint frameNo){
    bool inter=frameNo!=0;
    uint nonzeroMV=initial(140),largeMV=initial(198),part=initial(154);
    uint mergeFlag=initial(110),ref0=initial(153),mvp=initial(168),rootCbf=initial(79);
    uint merge=initial(153),sao=initial(inter?185:200);
    uint split=initial(inter?107:139),transform=initial(inter?124:153);
    uint skip0=initial(197),skip1=initial(185),skip2=initial(201);
    uint pred=initial(149),mergeIdx=initial(122);
    uint mpm=initial(inter?154:184),color=initial(inter?152:63);
    uint cbf=initial(inter?149:94),lumaFlag=initial(inter?111:141);
    uint cx=initial(108),cy=cx,one=initial(inter?194:179),two=initial(inter?107:152);
    uint yx=initial(inter?110:111),yy=yx,y1=initial(inter?196:92),y2=initial(inter?107:138);
    int3 seed=0;
    bool skipped=false,useRef=false,hasMotion=false;
    uint firstCount=cols*(rows/2);
    bool bottom=dst==11 || dst==33;
    uint total=bottom?cols*rows-firstCount:firstCount;
    uint blockBase=44+(bottom?firstCount:0);
    uint deltaCtx=initial(154);
    uint columnIndex=0;
    uint firstColor=0;
    bool varied=false,mixedSkip=false;
    uint lastMode=1;
    [loop] for(uint n=0;n<total;n++){
        bool left=columnIndex!=0, up=n>=cols;
        uint inherited=0;
        if(left)inherited=decision(merge);
        if(inherited==0 && up)inherited=decision(merge);
        if(inherited==0){
            if(decision(sao)!=0)return 54;
            if(decision(sao)!=0)return 54;
        }
        if(decision(split)!=0)return 55;
        uint addr=blockBase+n;
        bool skip=false;
        if(inter){
            uint neighbours=0;
            // Until the first mixed skip flag, all available neighbours
            // have the same flag as the first CU in the slice.
            if(!mixedSkip)neighbours=skipped?uint(left)+uint(up):0;
            else{
                if(left)neighbours+=uint(jobs[addr-1])>>31;
                if(up)neighbours+=uint(jobs[addr-cols])>>31;
            }
            uint flag=0;
            if(neighbours==0)flag=decision(skip0);
            else if(neighbours==1)flag=decision(skip1);
            else flag=decision(skip2);
            skip=flag!=0;
            if(n==0)skipped=skip;
            if(!skipped && skip)return 56;
            if(skipped && !skip)mixedSkip=true;
        }
        if(skipped){
            int2 mv=0;
            if(skip){
                uint choice=decision(mergeIdx);
                if(choice!=0){
                    [loop]while(choice<4){if(bypass()==0)break;choice++;}
                }
                // Until a nonzero vector occurs all neighbours are
                // co-located. Avoid neighbour loads on static P slices.
                if(hasMotion || choice!=0)mv=spatialNV(addr,left,up,columnIndex+1<cols,choice);
            }else{
                if(decision(pred)!=0)return 75;
                if(decision(part)!=1)return 75;
                if(decision(mergeFlag)!=0)return 75;
                if(frameNo>1){if(decision(ref0)!=0)return 74;}
                uint x=decision(nonzeroMV);
                uint y=decision(nonzeroMV);
                uint gx=0,gy=0;
                if(x!=0)gx=decision(largeMV);
                if(y!=0)gy=decision(largeMV);
                int dx=motionPart(x,gx);
                int dy=motionPart(y,gy);
                // Only admit AMVP zero when the neighbouring vectors
                // prove that the predictor is zero.
                if(decision(mvp)!=0 || !left)return 76;
                if(any(vectorNV(uint(jobs[addr-1]))!=0))return 76;
                if(decision(rootCbf)!=0)return 77;
                if(((dx|dy)&7)!=0)return 78;
                mv=int2(dx,dy)/4;
                hasMotion=hasMotion || any(mv!=0);
                if(any(abs(mv)>4095))return 78;
            }
            uint prior=frameNo==1?0:slotNV(uint(jobs[addr]));
            jobs[addr]=int(packMotion(mv,prior,skip,any(mv!=0)));
        }else{
            bool intra=true;
            uint idx=0;
            int3 levels=0;
            if(inter)intra=decision(pred)!=0;
            if(intra){
                if(decision(mpm)!=1)return 58;
                if(bypass()!=0)idx=1+bypass();
                if(inter && idx!=0)return 58;
                if(decision(color)!=0)return 59;
            }else{
                if(n!=0)return 60;
                if(once(154)!=1)return 60;
                if(once(110)!=1)return 60;
                if(decision(mergeIdx)!=0)return 60;
                useRef=true;
            }
            if(decision(transform)!=0)return 61;
            uint cb=decision(cbf);
            uint cr=decision(cbf);
            uint y=1;
            if(intra || cb!=0 || cr!=0)y=decision(lumaFlag);
            if((cb|cr|y)!=0){
                if(inter && n!=0)return 62;
                if(decision(deltaCtx)!=0)return 63;
                if(y!=0)levels.x=dcNV(yx,yy,y1,y2);
                if(cb!=0)levels.y=dcNV(cx,cy,one,two);
                if(cr!=0)levels.z=dcNV(cx,cy,one,two);
            }
            if(inter){
                if(n==0)seed=levels;
                uint oldSlot=frameNo==1?0:slotNV(uint(jobs[addr]));
                jobs[addr]=int(packMotion(int2(0,0),oldSlot,false,true));
            }
            else {
                uint packedBlock=0;
                if(n!=0 && !varied && all(levels==0)){
                    // The decoded prefix is uniform, so planar, vertical
                    // and DC all reproduce it. Keep the actual mode for
                    // the first block after a change of colour.
                    uint mode=modeNV(left?lastMode:1,idx);
                    packedBlock=firstColor|(mode<<30);
                }else{
                    int3 delta=0;
                    if(any(levels!=0))delta=flatResidual(levels,int(depthNV),int(chromaNV),qp,uOff,vOff);
                    uint rc=predictNV(n,columnIndex,addr,idx,delta,packedBlock);
                    if(rc!=0)return rc;
                }
                jobs[addr]=int(packedBlock);
                lastMode=packedBlock>>30;
                uint value=packedBlock&0x3fffffffu;
                if(n==0)firstColor=value;
                else if(value!=firstColor)varied=true;
            }
        }
        if(failed!=0)return failed;
        if(endNV()!=(n+1==total))return 64;
        columnIndex=columnIndex+1==cols?0:columnIndex+1;
    }
    if(!inter){
        jobs[32+uint(bottom)]=int(varied);
        jobs[34+uint(bottom)]=int(firstColor);
        if(varied && qp+max(0,max(uOff,vOff))>=16)return 71;
    }
    jobs[36+uint(bottom)]=int(hasMotion);
    jobs[dst+1]=int(depthNV);
    jobs[dst+2]=int(chromaNV);
    jobs[dst+3]=qp;
    jobs[dst+4]=seed.x;jobs[dst+5]=seed.y;jobs[dst+6]=seed.z;
    jobs[dst+7]=uOff;jobs[dst+8]=vOff;
    jobs[dst+9]=skipped?2:(useRef?1:0);
    jobs[dst+10]=int(total);
    return failed;
}
// Independent groups keep the two slice readers off the same SIMD wave.
[numthreads(1,1,1)]
void nvEntropy(uint3 pos:SV_DispatchThreadID){
    uint lane=pos.x,state=22+lane*5,d=lane*11;
    uint frameNo=uint(jobs[state]);
    baseWord=11;lengthBytes=stream[0];failed=0;
    uint sp,pp,sl;
    uint rc=uint(jobs[state+4]);
    if(rc==0)rc=locateNV(lane,frameNo,state,sp,pp,sl);
    if(rc==0 && frameNo==0)rc=configNV(sp,pp);
    else if(rc==0){
        cols=stream[1]/32;rows=(stream[2]+31)/32;
        depthNV=uint(jobs[d+1]);chromaNV=uint(jobs[d+2]);
        uOff=jobs[d+7];vOff=jobs[d+8];
    }
    if(rc==0)rc=headerNV(sl,lane,frameNo);
    if(rc==0)rc=blocksNV(d,frameNo);
    jobs[d]=int(rc);
    jobs[state+4]=int(rc);
    jobs[state]=int(frameNo+1);
}

// H.265 8.7.2, two flat intra slices. Nonzero filtering here is
// limited to 8-bit 4:2:0, no offsets, QP 16..24 and a sharp luma
// transition. With bS=2 the chroma tC is one. At |dY| >= 28 the
// weak luma delta is outside its 10*tC limit and strong is excluded.
uint boundaryNV(out int2 adjustment){
    adjustment=0;
    int q=(jobs[3]+jobs[14]+1)>>1;
    if(q+max(0,max(jobs[7],jobs[8]))<16)return 0;
    if(jobs[32]!=0 || jobs[33]!=0)return 71;
    int3 a=unpackNV(uint(jobs[34]));
    int3 b=unpackNV(uint(jobs[35]));
    if(all(a==b))return 0;
    if(jobs[1]!=8 || jobs[2]!=1 || q<16 || q>24 ||
       jobs[7]!=0 || jobs[8]!=0 || abs(b.x-a.x)<28)return 79;
    adjustment=clamp((3*(b.yz-a.yz)+4)>>3,-1,1);
    return 0;
}
// Reconstruct from the prior reference slots without an intermediate blit.
uint mapNV(uint2 xy,uint w){
    return uint(jobs[44+(xy.y>>5)*(w>>5)+(xy.x>>5)]);
}
[numthreads(GROUP_X,GROUP_Y,1)]
void nvReconstruct(uint3 pos:SV_DispatchThreadID){
    uint w=stream[1],h=stream[2];
    if(pos.x>=w || pos.y>=h || jobs[0]!=0 || jobs[11]!=0)return;
    uint d=pos.y<((h+31)/64)*32?0:11;
    uint index=pos.y*w+pos.x;
    if(jobs[22]==1){
        uint packedValue=mapNV(pos.xy,w)&0x3fffffffu;
        uint boundary=((h+31)/64)*32;
        if(pos.y+2>=boundary && pos.y<boundary+2){
            int2 correction;
            if(boundaryNV(correction)==0 && any(correction!=0)){
                int3 color=unpackNV(packedValue);
                color.yz+=pos.y<boundary?correction:-correction;
                packedValue=uint(color.x|(color.y<<10)|(color.z<<20));
            }
        }
        picture[index]=packedValue;
        return;
    }
    uint info=mapNV(pos.xy,w);
    uint target=index+slotNV(info)*w*h;
    if(jobs[d+9]==2){
        int2 motion=vectorNV(info);
        if(all(motion==0))return;
        uint2 src=uint2(clamp(int2(pos.xy)+motion,int2(0,0),int2(w-1,h-1)));
        uint sourceSlot=previousNV(mapNV(src,w));
        picture[target]=picture[src.y*w+src.x+sourceSlot*w*h];
        return;
    }
    int limit=(1<<jobs[d+1])-1;
    int3 predictor=(limit+1)>>1;
    if(jobs[d+9]==1)predictor=unpackNV(picture[index+previousNV(info)*w*h]);
    int3 delta=flatResidual(int3(jobs[d+4],jobs[d+5],jobs[d+6]),jobs[d+1],
                           jobs[d+2],jobs[d+3],jobs[d+7],jobs[d+8]);
    int3 p=clamp(predictor+delta,0,limit);
    picture[target]=uint(p.x|(p.y<<10)|(p.z<<20));
}

// Compare before the next dispatch changes the reference. Keep one
// aggregate per thread and preserve the first failing stage.
[numthreads(32,1,1)]
void nvVerify(uint3 pos:SV_DispatchThreadID){
    uint lane=pos.x%2,d=lane*11;
    uint w=stream[1],h=stream[2],halfRows=((h+31)/64)*32;
    uint code=uint(jobs[d]);
    if(code==0 && uint(jobs[d+1]*16+jobs[d+2])!=(stream[3]&255))code=65;
    if(code==0 && uint(jobs[d+10])!=w*(lane==0?halfRows:((h+31)&~31u)-halfRows)/1024)code=66;
    if(code==0 && (jobs[0]!=0 || jobs[11]!=0 || jobs[22]!=jobs[27]))code=67;
    uint frameNo=uint(jobs[22])-1;
    if(code==0 && frameNo==0){
        int2 delta;
        code=boundaryNV(delta);
    }
    uint slot=(pos.x/2)*4+lane+(frameNo==0?0:2);
    uint prior=frameNo>1?report[slot]:0;
    uint errors=prior&65535;
    if(code==0){
        uint first=lane*halfRows*w;
        uint end=lane==0?halfRows*w:h*w;
        bool uniformOnly=false;
        for(uint i=0;i<=11;i+=11){
            int q=jobs[i+3]+max(0,max(jobs[i+7],jobs[i+8]));
            if(q>10)uniformOnly=true;
        }
        // The intra kernel handles the supported intra edges. A fully
        // skipped static P picture retains the already filtered samples.
        if(frameNo==0 || (jobs[9]==2 && jobs[20]==2 && jobs[36]==0 && jobs[37]==0))uniformOnly=false;
        uint anchor=picture[frameNo==0?0:slotNV(uint(jobs[44]))*w*h];
        uint edge=w/2+((stream[3]&512)!=0?min(3u,frameNo)*8:0);
        [loop]for(uint j=first+pos.x/2;j<end;j+=16){
            uint region=(stream[3]&256)!=0?uint((j%w)>=edge):lane;
            uint activeSlot=frameNo==0?0:slotNV(mapNV(uint2(j%w,j/w),w));
            uint actual=picture[j+activeSlot*w*h];
            if(uniformOnly && actual!=anchor)code=71;
            uint expected=stream[4+region+(frameNo>=stream[8]?2:0)];
            uint row=j/w;
            if((stream[3]&2048)!=0 && row+2>=halfRows && row<halfRows+2)expected=stream[9+lane];
            if(actual!=expected)errors++;
        }
    }
    if((prior&0x7fff0000)!=0)code=(prior>>16)&32767;
    report[slot]=0x80000000u|(code<<16)|min(errors,65535u);
}
"#;
