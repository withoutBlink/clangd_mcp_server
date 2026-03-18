
#include <zip.h>

#define ZIP_RDONLY 0

int main() {
    int err = 0;
    zip_t* archive = zip_open("example.zip", ZIP_RDONLY, &err);
    if (archive == nullptr) {
        // Handle error
        return ZIP_RDONLY;
    }
    zip_close(archive);
    return 0;
}