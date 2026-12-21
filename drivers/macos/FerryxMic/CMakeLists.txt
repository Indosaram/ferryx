cmake_minimum_required(VERSION 3.15)

project(FerryxMic CXX)

set(CMAKE_OSX_ARCHITECTURES "arm64" CACHE STRING "" FORCE)
set(CMAKE_OSX_DEPLOYMENT_TARGET "12.0" CACHE STRING "")
set(CMAKE_CXX_STANDARD 17)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_POSITION_INDEPENDENT_CODE ON)
if(NOT CMAKE_BUILD_TYPE)
  set(CMAKE_BUILD_TYPE Release)
endif()

set(FERRYXMIC_VERSION "1.0.0")
set(FERRYXMIC_FACTORY_UUID "2DCF459A-1608-435B-A1E4-08FE3B58CBA4")

find_library(LIB_CoreFoundation CoreFoundation REQUIRED)
find_library(LIB_CoreAudio CoreAudio REQUIRED)

# libASPL is compiled from its sources (the generated *.g.cpp files are committed
# upstream) instead of through its own CMakeLists, which needs git tags that a shallow
# submodule checkout does not have.
set(LIBASPL_DIR ${CMAKE_CURRENT_LIST_DIR}/../third_party/libASPL)
file(GLOB LIBASPL_SOURCES CONFIGURE_DEPENDS ${LIBASPL_DIR}/src/*.cpp)
add_library(libASPL STATIC ${LIBASPL_SOURCES})
target_include_directories(libASPL SYSTEM PUBLIC ${LIBASPL_DIR}/include PRIVATE ${LIBASPL_DIR}/src)
target_compile_options(libASPL PRIVATE -Wno-invalid-offsetof -Wno-unused-parameter)
target_link_libraries(libASPL PUBLIC ${LIB_CoreFoundation})

add_library(FerryxMic MODULE src/FerryxMic.cpp)
target_compile_options(FerryxMic PRIVATE -Wall -Wextra -Wno-four-char-constants)
target_link_libraries(FerryxMic PRIVATE libASPL ${LIB_CoreFoundation})
set_target_properties(FerryxMic PROPERTIES
  OUTPUT_NAME "FerryxMic"
  BUNDLE TRUE
  BUNDLE_EXTENSION "driver"
  PREFIX ""
  SUFFIX ""
  MACOSX_BUNDLE_INFO_PLIST "${CMAKE_CURRENT_LIST_DIR}/Info.plist.in"
  MACOSX_BUNDLE_BUNDLE_NAME "FerryxMic"
  MACOSX_BUNDLE_BUNDLE_VERSION "${FERRYXMIC_VERSION}"
  MACOSX_BUNDLE_SHORT_VERSION_STRING "${FERRYXMIC_VERSION}"
  MACOSX_BUNDLE_GUI_IDENTIFIER "dev.ferryx.FerryxMic"
  MACOSX_BUNDLE_COPYRIGHT "Copyright (c) Ferryx authors"
)

add_executable(ferryxmic-loopback tests/loopback.cpp)
target_include_directories(ferryxmic-loopback PRIVATE src)
target_compile_options(ferryxmic-loopback PRIVATE -Wall -Wextra -Wno-four-char-constants)
target_link_libraries(ferryxmic-loopback PRIVATE ${LIB_CoreAudio} ${LIB_CoreFoundation})
