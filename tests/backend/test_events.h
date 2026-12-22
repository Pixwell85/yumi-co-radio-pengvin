// SPDX-License-Identifier: GPL-3.0-or-later
#pragma once
#include <sys/eventfd.h>
#include <unistd.h>
#include <poll.h>
#include <cerrno>
#include <chrono>
#include <cstdint>
#include <functional>
#include <stdexcept>

// Real callbacks wake the test driver. The clock only bounds a failed wait;
// neither elapsed time nor a number of driver iterations establishes readiness.
class TestEvents {
    int fd=eventfd(0,EFD_CLOEXEC|EFD_NONBLOCK);
public:
    TestEvents() { if(fd<0)throw std::runtime_error("test eventfd failed"); }
    ~TestEvents(){close(fd);}
    TestEvents(const TestEvents&)=delete;
    TestEvents& operator=(const TestEvents&)=delete;
    void signal() noexcept {
        const uint64_t one=1;
        while(write(fd,&one,sizeof one)<0 && errno==EINTR) {}
    }
    bool until(const std::function<bool()>& ready,const std::function<void()>& service={},
               std::chrono::milliseconds timeout=std::chrono::seconds(5)) {
        const auto deadline=std::chrono::steady_clock::now()+timeout;
        for (;;) {
            uint64_t pending;
            while(read(fd,&pending,sizeof pending)<0 && errno==EINTR) {}
            if(service)service();
            if(ready())return true;
            const auto now=std::chrono::steady_clock::now();
            if(now>=deadline)return false;
            pollfd event{fd,POLLIN,0};
            const auto remaining=std::chrono::ceil<std::chrono::milliseconds>(deadline-now).count();
            if(poll(&event,1,int(remaining))<0 && errno!=EINTR)
                throw std::runtime_error("test event wait failed");
        }
    }
};
