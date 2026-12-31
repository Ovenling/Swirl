// Observe the owned KWin virtual output's real software-rendered QImage.
// KWin 6.6 ScreenShot2 supports only EGL and CI has no DRM render node.
// This calls the original renderer unchanged; it never draws test pixels.
#include <QImage>
#include <QPainter>
#include <dlfcn.h>
#include <cstdio>
#include <cstdlib>
#include <cstring>

bool QPainter::end()
{
    static auto original = reinterpret_cast<bool (*)(QPainter *)>(dlsym(RTLD_NEXT, "_ZN8QPainter3endEv"));
    if (!original) std::abort();
    auto *target = device();
    const char *owned = std::getenv("SWIRL_PRIVATE_COMPOSITOR_TEST");
    const char *runtime = std::getenv("XDG_RUNTIME_DIR");
    const bool capture = owned && std::strcmp(owned, "1") == 0 && runtime
        && std::strncmp(runtime, "/tmp/swirl-native-comp-", 23) == 0
        && target && target->devType() == QInternal::Image
        && target->width() == 800 && target->height() == 600;
    const bool result = original(this);
    if (capture && result) {
        const auto destination = QString::fromUtf8(runtime) + QStringLiteral("/kwin-frame.png");
        const auto pending = destination + QStringLiteral(".next");
        if (static_cast<QImage *>(target)->save(pending, "PNG")) {
            std::rename(pending.toUtf8().constData(), destination.toUtf8().constData());
        }
    }
    return result;
}
