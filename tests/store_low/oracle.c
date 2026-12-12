#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#define DECL(S,M) extern void S(void *,int64_t); extern int64_t M(void *,int64_t,int64_t)
DECL(s8,m8); DECL(s16,m16); DECL(s32,m32); DECL(u8s,u8m); DECL(u16s,u16m); DECL(u32s,u32m);
typedef void (*write_fn)(void*,int64_t);
typedef int64_t (*both_fn)(void*,int64_t,int64_t);
extern _Bool signed_byte(const void *);
extern _Bool unsigned_word(const void *);
extern _Bool signed_word(const void *);
int main(void){
 for(unsigned v=0;v<=0xffff;v++){
  const uint8_t p[]={0x55,v&255,v>>8,0xaa};
  if(signed_byte(p)!=((int8_t)v>=-64) ||
     unsigned_word(p)!=(v<0xc001) ||
     signed_word(p)!=((int16_t)v<=-129)){
   fprintf(stderr,"bad packed comparison %u\n",v);
   return 1;
  }
 }
 const unsigned sizes[]={1,2,4,1,2,4};
 const write_fn writes[]={s8,s16,s32,u8s,u16s,u32s};
 const both_fn both[]={m8,m16,m32,u8m,u16m,u32m};
 uint64_t state=1901;
 unsigned n=0;
 for(unsigned i=0;i<1024;i++){
  state^=state<<13;state^=state>>7;state^=state<<17;
  const uint64_t vals[]={0,0xffffffffffffffffULL,1ULL<<63,0xffff800180018001ULL,0xffff7fff7fff7fffULL,state};
  const uint64_t v=i<5?vals[i]:state;
  for(unsigned c=0;c<6;c++)for(unsigned off=0;off<8;off++)for(unsigned multi=0;multi<2;multi++){
   uint8_t buf[32],expect[32]; memset(buf,165,sizeof buf);memset(expect,165,sizeof expect);
   unsigned size=sizes[c],bits=size*8; uint64_t mask=(1ULL<<bits)-1,low=v&mask,ext=low;
   if(c<3&&(low>>(bits-1)))ext|=~mask;
   uint64_t seed=0x857419a39b65d782ULL;
   if(multi){
    uint64_t got=both[c](&buf[off+1],(int64_t)v,(int64_t)seed);
    if(got!=ext+seed){fprintf(stderr,"bad observed cast %u %u %u\n",i,c,off);return 1;}
   }else{writes[c](&buf[off+1],(int64_t)v);}
   for(unsigned j=0;j<size;j++)expect[off+2+j]=low>>(8*j);
   if(memcmp(buf,expect,sizeof buf)){fprintf(stderr,"bad write %u %u %u\n",i,c,off);return 1;}
   n++;
  }
 }
 printf("%u packed field writes and both boundary canaries checked\n",n);
}
