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
    [loop] for(uint n=0;n<7 && span<256;n++){span<<=1;offset=(offset<<1)|bitIn();}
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
"#;
