// SPDX-License-Identifier: GPL-3.0-or-later
#include "pipewire_audio.h"
#include "spotify_radio.h"
#include "mock_spotify.h"
#include <pipewire/pipewire.h>
#include <spa/param/audio/format-utils.h>
#include <spa/param/props.h>
#include <atomic>
#include <chrono>
#include <cmath>
#include <cstdio>
#include <cstdlib>
#include <fstream>
#include "test_events.h"
#include <unistd.h>
#include <spawn.h>
#include <poll.h>
#include <signal.h>
#include <sys/wait.h>
#include "graph.h"
extern char **environ;
static void check(bool v,const char *message) { if (!v) { std::fprintf(stderr,"FAIL: %s\n",message); std::exit(1); } }
// Each probe records observed buffers, including their sample peaks. Silence
// and gain checks require fresh callbacks; they never pass just because we waited.
struct AudioProbe {
    TestEvents& events;
    std::atomic<int> peak{},lastPeak{};
    std::atomic<uint64_t> frames{},buffers{};
    explicit AudioProbe(TestEvents& e):events(e){}
    void record(int value,uint64_t count) {
        auto old=peak.load();while(old<value && !peak.compare_exchange_weak(old,value)){}
        lastPeak=value;frames.fetch_add(count);buffers.fetch_add(1);events.signal();
    }
    bool level(const std::function<bool(int)>& accepts,const std::function<void()>& service={}) {
        auto seen=buffers.load(),lastFrames=frames.load();
        uint64_t matchingFrames=0;unsigned observations=0;
        return events.until([&]{
            const auto next=buffers.load();if(next==seen)return false;seen=next;
            const auto count=frames.load();const auto value=lastPeak.load();
            if(accepts(value)){++observations;matchingFrames+=count-lastFrames;}
            else {observations=0;matchingFrames=0;}
            lastFrames=count;
            return observations>=3 && (value==0 || matchingFrames>=4096);
        },service);
    }
};
class SoundFixture : public AudioProbe {
    pw_thread_loop *loop{};
    pw_stream *sink{}, *source{};
    uint64_t frame{};
    static void capture(void *data) {
        auto& s=*static_cast<SoundFixture*>(data);
        auto *buf=pw_stream_dequeue_buffer(s.sink); if (!buf) return;
        const auto& d=buf->buffer->datas[0];
        if (d.data && d.chunk) {
            const auto *samples=reinterpret_cast<const short*>(static_cast<const char*>(d.data)+d.chunk->offset);
            int peak=0;
            for (uint32_t i=0;i<d.chunk->size/2;++i) peak=std::max(peak,std::abs(int(samples[i])));
            s.record(peak,d.chunk->size/4);
        }
        pw_stream_queue_buffer(s.sink,buf);
    }
    static void play(void *data) {
        auto& s=*static_cast<SoundFixture*>(data);
        auto *buf=pw_stream_dequeue_buffer(s.source); if (!buf) return;
        auto& d=buf->buffer->datas[0];
        if (d.data && d.chunk) {
            const auto n=uint32_t(std::min<uint64_t>(buf->requested ? buf->requested : 1024,d.maxsize/4));
            auto *samples=static_cast<short*>(d.data);
            for (uint32_t i=0;i<n;++i) {
                const auto v=short(10000*std::sin(double(s.frame++)*6.28318530718*440/48000));
                samples[i*2]=samples[i*2+1]=v;
            }
            d.chunk->offset=0; d.chunk->stride=4; d.chunk->size=n*4; buf->size=n;
        }
        pw_stream_queue_buffer(s.source,buf);
        s.events.signal();
    }
public:
    void volume(float value) {
        pw_thread_loop_lock(loop);
        float values[]={value,value};
        check(pw_stream_set_control(source,SPA_PROP_channelVolumes,2,values,0)>=0,"source volume control");
        pw_thread_loop_unlock(loop);
    }
    float volume() {
        pw_thread_loop_lock(loop);
        const auto *control=pw_stream_get_control(source,SPA_PROP_channelVolumes);
        const auto result=control && control->n_values ? control->values[0] : -1.f;
        pw_thread_loop_unlock(loop); return result;
    }
    SoundFixture(TestEvents& events,const char* outputName="radio-test-output",const char* sourceName="radio-test-spotify",const char* app="Spotify",bool nodePid=true) : AudioProbe(events) {
        pw_init(nullptr,nullptr); loop=pw_thread_loop_new("radio-test",nullptr);
        check(loop,"fixture loop");
        static const auto sinkEvents=[] { pw_stream_events e{}; e.version=PW_VERSION_STREAM_EVENTS; e.process=capture; return e; }();
        static const auto sourceEvents=[] { pw_stream_events e{}; e.version=PW_VERSION_STREAM_EVENTS; e.process=play; return e; }();
        auto *sinkProps=pw_properties_new(PW_KEY_NODE_NAME,outputName,PW_KEY_MEDIA_CLASS,"Audio/Sink",
            PW_KEY_NODE_VIRTUAL,"true","priority.session","1000",PW_KEY_NODE_AUTOCONNECT,"false",nullptr);
        sink=pw_stream_new_simple(pw_thread_loop_get_loop(loop),"test-output",sinkProps,&sinkEvents,this);
        const auto pid=std::to_string(getpid());
        auto *sourceProps=pw_properties_new(PW_KEY_NODE_NAME,sourceName,PW_KEY_APP_NAME,app,
            PW_KEY_APP_PROCESS_ID,pid.c_str(),PW_KEY_TARGET_OBJECT,outputName,PW_KEY_MEDIA_CLASS,"Stream/Output/Audio",nullptr);
        if (!nodePid) pw_properties_set(sourceProps,PW_KEY_APP_PROCESS_ID,nullptr);
        source=pw_stream_new_simple(pw_thread_loop_get_loop(loop),"test-spotify",sourceProps,&sourceEvents,this);
        check(sink && source,"fixture streams");
        uint8_t storage[1024]; spa_pod_builder builder=SPA_POD_BUILDER_INIT(storage,sizeof storage);
        spa_audio_info_raw format{}; format.format=SPA_AUDIO_FORMAT_S16; format.rate=48000; format.channels=2;
        format.position[0]=SPA_AUDIO_CHANNEL_FL; format.position[1]=SPA_AUDIO_CHANNEL_FR;
        const spa_pod *params[]={spa_format_audio_raw_build(&builder,SPA_PARAM_EnumFormat,&format)};
        check(pw_stream_connect(sink,PW_DIRECTION_INPUT,PW_ID_ANY,pw_stream_flags(PW_STREAM_FLAG_MAP_BUFFERS|PW_STREAM_FLAG_RT_PROCESS),params,1)>=0,"fixture sink connect");
        check(pw_stream_connect(source,PW_DIRECTION_OUTPUT,PW_ID_ANY,pw_stream_flags(PW_STREAM_FLAG_MAP_BUFFERS|PW_STREAM_FLAG_RT_PROCESS|PW_STREAM_FLAG_AUTOCONNECT),params,1)>=0,"fixture source connect");
        check(pw_thread_loop_start(loop)>=0,"fixture loop start");
    }
    ~SoundFixture() { pw_thread_loop_stop(loop); pw_stream_destroy(source); pw_stream_destroy(sink); pw_thread_loop_destroy(loop); }
};
// Mirrors Discord's per-application capture node; all audio stays on the
// isolated test server and terminates in memory.
class CaptureFixture : public AudioProbe {
    pw_thread_loop *loop{};
    pw_stream *stream{};
    static void process(void* data) {
        auto& self=*static_cast<CaptureFixture*>(data);
        auto* buffer=pw_stream_dequeue_buffer(self.stream); if (!buffer) return;
        const auto& d=buffer->buffer->datas[0];
        if (d.data && d.chunk) {
            const auto* samples=reinterpret_cast<const short*>(static_cast<const char*>(d.data)+d.chunk->offset);
            int peak=0;
            for (uint32_t i=0;i<d.chunk->size/2;++i) peak=std::max(peak,std::abs(int(samples[i])));
            self.record(peak,d.chunk->size/4);
        }
        pw_stream_queue_buffer(self.stream,buffer);
    }
public:
    CaptureFixture(TestEvents& events,const char* name,const std::string& target) : AudioProbe(events) {
        loop=pw_thread_loop_new("share-test",nullptr);
        static const auto streamEvents=[] {pw_stream_events e{};e.version=PW_VERSION_STREAM_EVENTS;e.process=process;return e;}();
        auto* props=pw_properties_new(PW_KEY_NODE_NAME,name,PW_KEY_MEDIA_CLASS,"Stream/Input/Audio",
            PW_KEY_TARGET_OBJECT,target.c_str(),PW_KEY_APP_NAME,"Screen share fixture",nullptr);
        stream=pw_stream_new_simple(pw_thread_loop_get_loop(loop),"application capture",props,&streamEvents,this);
        check(stream,"capture fixture stream");
        uint8_t storage[1024];spa_pod_builder builder=SPA_POD_BUILDER_INIT(storage,sizeof storage);
        spa_audio_info_raw format{};format.format=SPA_AUDIO_FORMAT_S16;format.rate=48000;format.channels=2;
        format.position[0]=SPA_AUDIO_CHANNEL_FL;format.position[1]=SPA_AUDIO_CHANNEL_FR;
        const spa_pod* params[]={spa_format_audio_raw_build(&builder,SPA_PARAM_EnumFormat,&format)};
        check(pw_stream_connect(stream,PW_DIRECTION_INPUT,PW_ID_ANY,
            pw_stream_flags(PW_STREAM_FLAG_MAP_BUFFERS|PW_STREAM_FLAG_AUTOCONNECT),params,1)>=0,"capture fixture connect");
        check(pw_thread_loop_start(loop)>=0,"capture fixture start");
    }
    ~CaptureFixture(){pw_thread_loop_stop(loop);pw_stream_destroy(stream);pw_thread_loop_destroy(loop);}
};
// A host PCM consumer: the production adapter supplies PengVIn's Streams API.
// Keeping it separate from the desktop sink proves there is no direct leakage.
struct HostOutput : AudioProbe {
    std::atomic<uint64_t> flushes{};
    explicit HostOutput(TestEvents& events):AudioProbe(events){}
    static size_t write(void *context,const float *pcm,size_t count) {
        auto& self=*static_cast<HostOutput*>(context);
        int peak=0;
        for (size_t i=0;i<count;++i) { check(std::isfinite(pcm[i]) && std::abs(pcm[i])<=1,"bounded host PCM"); peak=std::max(peak,int(std::abs(pcm[i])*32768)); }
        self.record(peak,count/2);return count;
    }
    static void flush(void *context) { auto& self=*static_cast<HostOutput*>(context);self.flushes.fetch_add(1);self.record(0,0); }
    sr_output output() { return {this,write,flush}; }
};
int main(int argc,char** argv) {
    using namespace std::chrono_literals;
    TestEvents events;
    HostOutput host(events);const auto output=host.output();
    const auto range=[](int low,int high){return [=](int value){return value>=low && value<=high;};};
    if (argc==3 && std::string(argv[1])=="--crash-worker") {
        Graph observer(events);
        radio::AudioConfig config;config.dataDir=argv[2];config.spatial.targetRms=0;
        radio::PipeWireAudio audio(config,output);
        radio::MixState state;state.hardMute=false;state.mode=1;state.gain={1,1};
        const auto service=[&]{state.time=radio::monotonicNs();audio.update(state);audio.service(getppid());};
        // Actual rendered PCM proves exclusive routing and volume ownership.
        if(!host.level(range(9901,10049),service))return 3;
        const char ready='R';write(STDOUT_FILENO,&ready,1);pause();return 2;
    }
    check(std::getenv("SR_TEST_ROOT"),"must run in isolated_audio.py");
    auto graph=std::make_unique<Graph>(events);
    // Spotify's native stream has no node PID; client identity must still work.
    {
        SoundFixture native(events,"radio-native-output","radio-native-spotify","Spotify",false);
        check(graph->waitLinks("radio-native-spotify","radio-native-output",2),"native source connected before takeover");
        radio::AudioConfig nativeConfig;nativeConfig.spatial.targetRms=0;
        radio::PipeWireAudio audio(nativeConfig,output);
        radio::AudioStats stats;
        check(native.level(range(9901,10049),[&]{stats=audio.service(0);}),"native desktop PCM observed without an owner");
        check(stats.routed==0,"client PID cannot route without an MPRIS owner");
        radio::MixState state;state.hardMute=false;state.mode=1;state.gain={1,1};
        const auto service=[&]{state.time=radio::monotonicNs();audio.update(state);stats=audio.service(getpid());};
        check(events.until([&]{return stats.routed==1 && stats.captured>10000;},service),"native client PID routes Spotify without a node PID");
        native.peak=0;
        check(host.level(range(9901,10049),service),"native Spotify delivers full-level title PCM");
        check(native.peak.load()==0 && graph->linksTo("radio-native-spotify","radio-native-output")==0,
              "native Spotify reaches only the title output");
    }
    check(graph->waitRemoved("radio-native-spotify") && graph->waitRemoved("radio-native-output"),"native fixtures removed before the next scenario");
    auto sound=std::make_unique<SoundFixture>(events);
    auto browser=std::make_unique<SoundFixture>(events,"radio-browser-output","radio-browser","Browser");
    check(graph->waitLinks("radio-test-spotify","radio-test-output",2),"Spotify fixture connected before takeover");
    check(graph->waitLinks("radio-browser","radio-browser-output",2),"browser fixture connected before isolation checks");
    check(sound->level(range(9901,10049)),"direct Spotify tone reaches original sink");
    radio::AudioConfig config;config.spatial.targetRms=0;
    const auto data=std::string(std::getenv("SR_TEST_ROOT"))+"/recovery";
    std::filesystem::create_directories(data);config.dataDir=data;
    {
        radio::PipeWireAudio audio(config,output);
        radio::MixState state;state.hardMute=false;state.mode=1;state.gain={1,1};
        radio::AudioStats stats;
        const auto service=[&]{state.time=radio::monotonicNs();audio.update(state);stats=audio.service(getpid());};
        check(events.until([&]{return stats.routed==1 && stats.captured>10000 && stats.rendered>10000;},service),"Spotify routed and PCM flows");
        check(graph->outgoing("radio-browser")==2,"unrelated browser retains its stereo route");
        check(graph->outgoing("radio-test-spotify")==2,"Spotify has one stereo route, not duplicate playback");
        sound->peak=0;
        check(host.level(range(9901,10049),service),"full radio volume preserves source level without a private attenuation");
        check(sound->peak.load()==0,"Spotify desktop output is silent during title playback");
        for(float slider:{.2f,0.f,1.f,.2f}) {
            sound->volume(slider);
            check(events.until([&]{return std::abs(sound->volume()-slider)<.001f;},service),"Spotify slider's stored value is preserved");
            check(host.level(range(9901,10049),service),"Spotify slider, including zero, does not change title PCM");
        }
        state.hardMute=true;sound->peak=0;
        check(host.level(range(0,0),service),"pause is acknowledged by fresh mute callbacks");
        check(sound->peak.load()==0,"confirmed pause produces silence without direct leakage");
    }
    check(graph->waitLinks("radio-test-spotify","radio-test-output",2),"shutdown restores desktop links");
    check(sound->level(range(1901,2099)),"shutdown restores desktop route and the latest Spotify slider value");
    sound->volume(1.f);
    check(sound->level(range(9901,10049)),"desktop volume restored before sharing");
    // Reproduce independent captures of Spotify and the title's audio. Every
    // readiness check observes the graph or fresh PCM, never elapsed time.
    {
        SoundFixture game(events,"share-speakers","share-game","Game");
        check(graph->waitLinks("share-game","share-speakers",2),"the title output connected before sharing");
        CaptureFixture gameCapture(events,"share-game-capture","share-game");
        check(graph->waitLinks("share-game","share-game-capture",2),"the title capture connected before sharing");
        std::unique_ptr<CaptureFixture> direct;
        {
            radio::PipeWireAudio audio(config,output);
            radio::MixState state;state.hardMute=false;state.mode=1;state.gain={1,1};
            const auto service=[&]{state.time=radio::monotonicNs();audio.update(state);audio.service(getpid());};
            check(host.level(range(9901,10049),service),"title PCM established before sharing");
            for(int attempt=0;attempt<3;++attempt) {
                direct=std::make_unique<CaptureFixture>(events,"share-spotify-capture",attempt%2 ? "radio-test-spotify" : graph->serial("radio-test-spotify"));
                check(graph->waitLinks("radio-test-spotify","share-spotify-capture",2),"direct sharing capture connected before isolation");
                check(graph->waitLinks("radio-test-spotify","share-spotify-capture",0,service),"direct sharing capture isolated before sampling");
                direct->peak=0;
                check(host.level(range(9901,10049),service),"screen sharing preserves Spotify in the title");
                check(direct->peak.load()==0 && graph->linksTo("radio-test-spotify","share-spotify-capture")==0,"sharing excludes direct Spotify capture");
                check(gameCapture.level(range(9901,10049),service) && graph->linksTo("share-game","share-game-capture")==2,"the title capture remains connected");
                check(graph->linksTo("share-game","share-speakers")==2,"the title output routing is untouched");
                state.volume=.25f;
                check(host.level(range(2401,2699),service) && direct->peak.load()==0,"shared Spotify cannot bypass the title volume slider");
                state.volume=1;state.hardMute=true;
                check(host.level(range(0,0),service) && direct->peak.load()==0,"shared Spotify cannot bypass the title pause");
                state.hardMute=false;
                if(attempt<2) {
                    direct.reset();
                    check(graph->waitRemoved("share-spotify-capture"),"sharing capture removed before name reuse");
                }
            }
        }
        check(graph->waitLinks("radio-test-spotify","share-spotify-capture",2),"shutdown restores surviving direct capture");
    }
    for(const char* name:{"share-spotify-capture","share-game-capture","share-game","share-speakers"})
        check(graph->waitRemoved(name),"sharing fixtures removed before the next scenario");
    for(const char* key:{"target.object","target.node"}) {
        auto retargeted=std::make_unique<CaptureFixture>(events,"retargeted-share","radio-test-spotify");
        check(graph->waitLinks("radio-test-spotify","retargeted-share",2),"direct capture connected before isolation");
        {
            radio::PipeWireAudio audio(config,output);
            const auto service=[&]{audio.service(getpid());};
            check(graph->waitLinks("radio-test-spotify","retargeted-share",0,service),"direct capture isolated before retarget");
            graph->route("retargeted-share","radio-browser",key);
            check(graph->waitLinks("radio-browser","retargeted-share",2,service) && graph->waitLinks("radio-test-spotify","retargeted-share",0,service),"capture follows its manual target");
        }
        check(graph->waitLinks("radio-browser","retargeted-share",2) && graph->linksTo("radio-test-spotify","retargeted-share")==0,"shutdown respects a capture retargeted by its user");
        retargeted.reset();
        check(graph->waitRemoved("retargeted-share"),"retargeted capture removed before name reuse");
    }
    // Both metadata protocols must relinquish route and capture ownership.
    for(const char* key:{"target.object","target.node"}) {
        auto moved=std::make_unique<CaptureFixture>(events,"manual-share","radio-test-spotify");
        check(graph->waitLinks("radio-test-spotify","manual-share",2),"capture connected before manual-route isolation");
        {
            radio::PipeWireAudio audio(config,output);
            const auto service=[&]{audio.service(getpid());};
            check(graph->waitLinks("radio-test-spotify","manual-share",0,service),"capture isolated before manual move");
            graph->route("radio-test-spotify","radio-browser-output",key);
            check(graph->waitLinks("radio-test-spotify","radio-browser-output",2,service),"manual route wins over owned target.object");
            check(graph->waitLinks("radio-test-spotify","manual-share",2,service),"manual route relinquishes capture ownership");
        }
        check(graph->waitLinks("radio-test-spotify","radio-browser-output",2),"shutdown preserves manual route");
        check(graph->waitLinks("radio-test-spotify","manual-share",2),"shutdown preserves relinquished capture");
        moved.reset();
        check(graph->waitRemoved("manual-share"),"manual capture removed before the next scenario");
        graph->route("radio-test-spotify","radio-test-output","target.node");
        graph->route("radio-test-spotify","radio-test-output");
        check(graph->waitLinks("radio-test-spotify","radio-test-output",2),"original route restored before the next scenario");
    }
    // Crash recovery must match endpoint identities and preserve source volume.
    sound->volume(.2f);
    check(sound->level(range(1901,2099)),"desktop source volume observed before crash");
    auto crashCapture=std::make_unique<CaptureFixture>(events,"crash-share","radio-test-spotify");
    auto expiredCapture=std::make_unique<CaptureFixture>(events,"expired-share","radio-test-spotify");
    check(graph->waitLinks("radio-test-spotify","crash-share",2),"surviving capture connected before crash worker");
    check(graph->waitLinks("radio-test-spotify","expired-share",2),"expiring capture connected before crash worker");
    int ready[2];check(pipe(ready)==0,"crash worker pipe");
    posix_spawn_file_actions_t actions;posix_spawn_file_actions_init(&actions);
    posix_spawn_file_actions_adddup2(&actions,ready[1],STDOUT_FILENO);posix_spawn_file_actions_addclose(&actions,ready[0]);
    char* args[]={argv[0],const_cast<char*>("--crash-worker"),const_cast<char*>(data.c_str()),nullptr};
    pid_t child{};check(posix_spawn(&child,argv[0],&actions,nullptr,args,environ)==0,"spawn crash worker");
    posix_spawn_file_actions_destroy(&actions);close(ready[1]);
    pollfd fd{ready[0],POLLIN,0};const auto signaled=poll(&fd,1,6000);
    char marker{};if(signaled>0)read(ready[0],&marker,1);close(ready[0]);
    kill(child,SIGKILL);waitpid(child,nullptr,0);
    check(marker=='R',"crash worker rendered exclusively before SIGKILL");
    check(graph->linksTo("radio-test-spotify","crash-share")==0,"crash worker isolated direct capture");
    {std::ifstream journal(std::filesystem::path(data)/"routes");std::string line;unsigned count=0;
     while(std::getline(journal,line))count+=line.starts_with("@capture ");
     check(count==4,"crash journal records both stereo captures");}
    expiredCapture.reset();
    check(graph->waitRemoved("expired-share"),"expired capture removed before replacing its identity");
    expiredCapture=std::make_unique<CaptureFixture>(events,"expired-share","radio-browser");
    check(graph->waitLinks("radio-browser","expired-share",2),"replacement capture connected before recovery");
    {
        radio::PipeWireAudio recovered(config,output);
        radio::MixState state;state.hardMute=false;state.mode=1;state.gain={1,1};
        const auto service=[&]{state.time=radio::monotonicNs();recovered.update(state);recovered.service(getpid());};
        check(host.level(range(9901,10049),service),"recovered instance takes exclusive ownership and renders PCM");
    }
    check(graph->waitLinks("radio-test-spotify","radio-test-output",2) && graph->targetsNode("radio-test-spotify","radio-test-output"),"restart restores original route after crash");
    check(sound->level(range(1901,2099)),"crash recovery restores Spotify volume limits as well as its route");
    check(graph->waitLinks("radio-test-spotify","crash-share",2),"crash recovery restores surviving capture");
    check(crashCapture->level(range(1901,2099)),"restored capture respects desktop volume limits");
    check(graph->linksTo("radio-test-spotify","expired-share")==0 && graph->linksTo("radio-browser","expired-share")==2,"expired capture identity never inherits recovery links");
    crashCapture.reset();expiredCapture.reset();
    check(graph->waitRemoved("crash-share") && graph->waitRemoved("expired-share"),"crash captures removed before runtime checks");
    sound->volume(1.f);
    check(sound->level(range(9901,10049)),"desktop source volume observed before runtime checks");
    auto mock=std::make_unique<MockSpotify>(events);
    const auto file=std::string(std::getenv("SR_TEST_ROOT"))+"/SpotifyRadio.ini";
    {std::ofstream ini(file);ini<<"invalid legacy INI must be ignored\n";}
    {std::ofstream saved(std::filesystem::path(data)/"volume");saved<<"0\n";}
    char error[256];auto* runtime=spotify_radio_create(data.c_str(),&output,error,sizeof error);
    check(runtime,error);
    check(!spotify_radio_create(data.c_str(),nullptr,error,sizeof error),"missing title output rejected");
    check(!spotify_radio_create(data.c_str(),&output,error,sizeof error),"duplicate runtime rejected");
    sr_state state{};state.size=sizeof state;state.abi=SR_ABI;state.receiver_volume=1;state.radio_volume=1;
    state.flags=SR_VALID|SR_FOCUSED;
    sr_info info{};info.size=sizeof info;info.abi=SR_ABI;
    const auto publish=[&]{
        state.timestamp_ns=radio::monotonicNs();
        const auto result=spotify_radio_publish(runtime,&state);
        check(result==0 || result==-2,"state publish accepts updates or reports bounded queue backpressure");
    };
    const auto snapshot=[&]{return spotify_radio_info(runtime,&info)==0;};
    const auto transport=[&](unsigned pauses,unsigned plays,bool playing){
        const auto reads=mock->reads.load();
        return events.until([&]{return mock->reads.load()>=reads+2 && mock->playing.load()==playing &&
            mock->pauseCount.load()==pauses && mock->playCount.load()==plays && snapshot() && bool(info.playing)==playing;},publish);
    };
    check(transport(1,0,false),"startup on foot pauses Spotify exactly once before first selection");
    state.flags|=SR_SELECTED|SR_POWERED|SR_INTERIOR|SR_WHEEL;
    check(transport(1,1,true),"first station selection resumes the startup pause through MPRIS");
    int previousPeak=-1;
    check(host.level([&](int value){const bool stable=value>100 && std::abs(value-previousPeak)<=4;previousPeak=value;return stable;},publish),"autoplay delivers stable normalized PCM despite legacy saved zero volume");
    const auto fullVolumePeak=host.lastPeak.load();
    check(events.until([&]{return snapshot() && info.rendered_frames>10000;},publish),"autoplay delivers PCM through the title output callback");
    state.radio_volume=.25f;
    check(host.level([&](int value){return std::abs(float(value)/fullVolumePeak-.25f)<.03f;},publish),"title radio volume applies its gain exactly once");
    state.radio_volume=0;
    check(host.level(range(0,0),publish),"title radio volume zero silences captured PCM");
    state.radio_volume=1;
    check(host.level([&](int value){return std::abs(float(value)/fullVolumePeak-1.f)<.03f;},publish),"title radio volume restored before transport checks");
    state.flags&=~SR_WHEEL;
    auto reads=mock->reads.load();
    check(events.until([&]{return mock->reads.load()>=reads+2;},publish),"closed-wheel state observed before queuing command");
    check(spotify_radio_command(runtime,SR_NEXT)==0,"closed-wheel command queued for eligibility check");
    reads=mock->reads.load();
    check(events.until([&]{return mock->reads.load()>=reads+2;},publish),"MPRIS cycles observed after closed-wheel command");
    check(mock->nextCount.load()==0,"next track ignored outside the switcher");
    state.flags|=SR_WHEEL;
    const auto detunePauses=mock->pauseCount.load(),detunePlays=mock->playCount.load();
    state.flags&=~(SR_SELECTED|SR_POWERED);
    check(transport(detunePauses+1,detunePlays,false),"stock station pauses Spotify exactly once");
    sound->peak=0;
    check(host.level(range(0,0),publish) && sound->peak.load()==0,"stock radio receives no captured or direct Spotify audio");
    state.flags|=SR_SELECTED|SR_POWERED;
    check(transport(detunePauses+1,detunePlays+1,true),"returning to Spotify resumes its station-switch pause");
    const auto pauseBaseline=mock->pauseCount.load(),playBaseline=mock->playCount.load();
    check(events.until([&]{return snapshot() && std::string(info.title)=="Test track" && info.routed_streams==1;},publish),"runtime MPRIS and audio integrated");
    check(spotify_radio_command(runtime,SR_NEXT)==0,"next command queued");
    check(events.until([&]{return mock->nextCount.load()==1 && snapshot() && std::string(info.title)=="Second track";},publish),"wheel next reaches selected MPRIS owner once and publishes metadata");
    // Observe mute callbacks and transport acknowledgements separately.
    state.flags&=~(SR_INTERIOR|SR_POWERED);
    sound->peak=0;
    check(host.level(range(0,0),publish) && sound->peak.load()==0,"vehicle exit mutes captured audio");
    check(transport(pauseBaseline+1,playBaseline,false),"vehicle exit pauses Spotify once");
    check(events.until([&]{return snapshot() && info.routed_streams==1;},publish),"vehicle exit retains capture to prevent direct playback leakage");
    state.flags|=SR_HEADPHONES|SR_POWERED;
    check(transport(pauseBaseline+1,playBaseline+1,true),"headphones resume the owned vehicle pause");
    state.flags&=~(SR_HEADPHONES|SR_POWERED);
    check(transport(pauseBaseline+2,playBaseline+1,false),"personal receiver off pauses once");
    state.flags|=SR_INTERIOR|SR_POWERED;
    check(transport(pauseBaseline+2,playBaseline+2,true),"vehicle reentry resumes an owned pause");
    state.flags|=SR_PAUSED;
    check(transport(pauseBaseline+3,playBaseline+2,false),"title pause controls Spotify once");
    state.flags&=~SR_PAUSED;
    check(transport(pauseBaseline+3,playBaseline+3,true),"owned pause resumes");
    check(spotify_radio_command(runtime,SR_TOGGLE)==0,"manual pause queued");
    check(transport(pauseBaseline+4,playBaseline+3,false),"manual pause acknowledged");
    state.flags|=SR_PAUSED;
    check(transport(pauseBaseline+4,playBaseline+3,false),"title pause preserves manual transport ownership");
    state.flags&=~SR_PAUSED;
    check(transport(pauseBaseline+4,playBaseline+3,false),"manually paused source not resumed");
    // Release the old stream before replacing its MPRIS owner. Otherwise
    // WirePlumber's sink-removal policy can pause the replacement session.
    graph->route("radio-test-spotify","radio-test-output");
    check(graph->waitLinks("radio-test-spotify","radio-test-output",2),"old session releases its route before owner replacement");
    check(sound->level(range(9901,10049),publish),"old session desktop PCM observed before owner replacement");
    mock.reset();
    check(events.until([&]{return snapshot() && info.routed_streams==0 && std::string(info.title).empty();},publish),"old MPRIS owner removed before replacement");
    check(graph->waitLinks("radio-test-spotify","radio-test-output",2),"old owner releases desktop route before replacement");
    mock=std::make_unique<MockSpotify>(events);
    check(events.until([&]{return mock->reads.load()>=2 && snapshot() && info.routed_streams==1 && std::string(info.title)=="Test track";},publish),"Spotify owner restart reconnects metadata and audio");
    check(mock->playCount.load()==0,"replacement Spotify session never inherits pause ownership");
    graph.reset();browser.reset();sound.reset();
    const char* controlText=std::getenv("SR_TEST_CONTROL_FD");check(controlText,"private server controller available");
    const int control=std::atoi(controlText);
    check(write(control,"restart\n",8)==8,"request private server restart");
    pollfd controlPoll{control,POLLIN,0};check(poll(&controlPoll,1,10000)>0,"server restart acknowledged");
    char response[6];check(read(control,response,sizeof response)==6 && std::string(response,6)=="ready\n","new PipeWire ready");
    graph=std::make_unique<Graph>(events);
    sound=std::make_unique<SoundFixture>(events);
    // Fresh PCM after reconnect cannot be satisfied by the old server's counters.
    check(host.level([&](int value){return value>100;},publish),"runtime renders fresh PCM after server restart");
    check(events.until([&]{return snapshot() && info.routed_streams==1 && info.captured_frames>10000;},publish),"runtime reconnects after PipeWire/WirePlumber restart");
    const auto before=std::chrono::steady_clock::now();
    spotify_radio_destroy(runtime);
    check(std::chrono::steady_clock::now()-before<3s,"shutdown joins bounded worker and restores routes");
    check(graph->waitLinks("radio-test-spotify","radio-test-output",2),"runtime shutdown restores the desktop route");
    std::puts("Isolated PipeWire routing, DSP, restoration and MPRIS runtime passed");
}
