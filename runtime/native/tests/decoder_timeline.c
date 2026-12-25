// Feed real B pictures in decode order and check identity in display order.
#include "../frame_timing.h"
#include "../../../modules/client/pyro/packets.h"
#include <assert.h>
#include <libavformat/avformat.h>
#include <stdio.h>
#include <string.h>
uint64_t ml_frame_clock(void) { static uint64_t tick=10000000; return ++tick; }
typedef struct Decoder Decoder;
Decoder *ml_decoder_open(const char *,int,int,unsigned,unsigned);
void ml_decoder_close(Decoder *);
int ml_decoder_send(Decoder *,const uint8_t *,int,const M7FrameMeta *);
int ml_decoder_receive(Decoder *,uint8_t *,int,M7FrameMeta *,const M7PyroPacket *,size_t,uint32_t);
int main(int argc,char **argv) {
    assert(argc==2);
    AVFormatContext *src=NULL; assert(avformat_open_input(&src,argv[1],NULL,NULL)==0);
    assert(avformat_find_stream_info(src,NULL)>=0);
    Decoder *d=ml_decoder_open(NULL,0,1,64,64); assert(d);
    AVPacket *p=av_packet_alloc(); uint8_t yuv[64*64*3/2];
    unsigned out=0,delayed=0; uint32_t prior=0;
    while (av_read_frame(src,p)>=0) {
        assert(p->pts>=0 && p->pts<900000);
        uint32_t pts=(uint32_t)p->pts;
        M7FrameMeta m={{pts,pts,1,0},pts+10,pts+100,0,0,0,pts+30000};
        assert(ml_decoder_send(d,p->data,p->size,&m)==0);
        for (;;) {
            M7FrameMeta got={0}; int n=ml_decoder_receive(d,yuv,sizeof yuv,&got,NULL,0,0);
            if (!n) break;
            assert(n==sizeof yuv && got.tags[0]==got.tags[1] && got.tags[0]>prior);
            assert(got.receive_us==got.tags[0]+10 && got.reassembled_us==got.tags[0]+100);
            assert(got.capture_host_us==got.tags[0]+30000);
            assert(got.decode_submit_us>got.reassembled_us);
            delayed+=(pts!=got.tags[0]); prior=got.tags[0]; ++out;
        }
        av_packet_unref(p);
    }
    assert(out>=20 && delayed>10);
    printf("Matched decode timelines across %u output pictures (%u delayed)\n",out,delayed);
    av_packet_free(&p); ml_decoder_close(d); avformat_close_input(&src);
}
