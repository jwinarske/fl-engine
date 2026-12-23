# The Windows libraries of an app's classic plugins (those with a
# `windows/CMakeLists.txt` and `native_build`), for tools/flutter-app/build.sh.
#
# A plugin's project is written for the app a `flutter create` makes: it is
# added to that app's project, which gives it `apply_standard_settings` and
# the targets `flutter` and `flutter_wrapper_plugin`. This is that much of
# the app's project, and no more. `flutter` gives the engine's headers and
# not its library: fl-dart is not flutter_windows.dll, so a plugin that
# calls the engine's C API (its registrar, a method channel from C++) does
# not link here, and is left out (#289). One that is only a library Dart
# opens by FFI (rive_common) builds as for the stock runner.
#
#   -D FLUTTER_ENGINE_DIR=<a windows-* engine artifacts directory with the
#      headers and cpp_client_wrapper>
#   -D FLUTTER_TARGET_PLATFORM=<windows-x64 | windows-arm64>, as the stock
#      tool passes it: a plugin with prebuilt libraries picks them by it
#   -D FL_PLUGIN=<name>=<plugin root>
#
# One plugin a build directory, so one that fails, as early as its
# configuring, leaves the others. Its targets are built as `fl_plugin`, and
# <build dir>/plugin.files lists what the app is shipped with: as the app
# template's generated_plugins.cmake has it, `<name>_plugin`'s library if
# there is that target (an FFI plugin has none, jni), and `<name>_bundled_libraries`.
cmake_minimum_required(VERSION 3.14)
project(fl_windows_plugins LANGUAGES CXX)
cmake_policy(VERSION 3.14...3.25)

set(CMAKE_CONFIGURATION_TYPES "Release" CACHE STRING "" FORCE)
add_definitions(-DUNICODE -D_UNICODE)

# As the app template's runner/CMakeLists.txt sets it.
function(APPLY_STANDARD_SETTINGS TARGET)
  target_compile_features(${TARGET} PUBLIC cxx_std_17)
  target_compile_options(${TARGET} PRIVATE /W4 /WX /wd"4100")
  target_compile_options(${TARGET} PRIVATE /EHsc)
  target_compile_definitions(${TARGET} PRIVATE "_HAS_EXCEPTIONS=0")
endfunction()

# As the app template's flutter/CMakeLists.txt defaults it.
if(NOT FLUTTER_TARGET_PLATFORM)
  set(FLUTTER_TARGET_PLATFORM "windows-x64")
endif()

set(WRAPPER_ROOT "${FLUTTER_ENGINE_DIR}/cpp_client_wrapper")
add_library(flutter INTERFACE)
target_include_directories(flutter INTERFACE "${FLUTTER_ENGINE_DIR}")
add_library(flutter_wrapper_plugin STATIC
  "${WRAPPER_ROOT}/core_implementations.cc"
  "${WRAPPER_ROOT}/standard_codec.cc"
  "${WRAPPER_ROOT}/plugin_registrar.cc"
)
apply_standard_settings(flutter_wrapper_plugin)
set_target_properties(flutter_wrapper_plugin PROPERTIES
  POSITION_INDEPENDENT_CODE ON CXX_VISIBILITY_PRESET hidden)
target_link_libraries(flutter_wrapper_plugin PUBLIC flutter)
target_include_directories(flutter_wrapper_plugin PUBLIC "${WRAPPER_ROOT}/include")

# The targets a directory and those under it make, as its `all` builds them:
# not those, or the directories, added EXCLUDE_FROM_ALL, which a stock
# `flutter build windows` does not build either (a vendored library's tests).
function(fl_targets dir out)
  set(targets)
  get_property(own DIRECTORY "${dir}" PROPERTY BUILDSYSTEM_TARGETS)
  foreach(target IN LISTS own)
    get_target_property(excluded ${target} EXCLUDE_FROM_ALL)
    if(NOT excluded)
      list(APPEND targets ${target})
    endif()
  endforeach()
  get_property(subdirs DIRECTORY "${dir}" PROPERTY SUBDIRECTORIES)
  foreach(sub IN LISTS subdirs)
    get_property(excluded DIRECTORY "${sub}" PROPERTY EXCLUDE_FROM_ALL)
    if(NOT excluded)
      fl_targets("${sub}" more)
      list(APPEND targets ${more})
    endif()
  endforeach()
  set(${out} ${targets} PARENT_SCOPE)
endfunction()

string(FIND "${FL_PLUGIN}" "=" at)
string(SUBSTRING "${FL_PLUGIN}" 0 ${at} name)
math(EXPR at "${at} + 1")
string(SUBSTRING "${FL_PLUGIN}" ${at} -1 root)
add_subdirectory("${root}/windows" "plugin")
add_custom_target(fl_plugin)
fl_targets("${root}/windows" targets)
foreach(target IN LISTS targets)
  get_target_property(type ${target} TYPE)
  if(NOT type STREQUAL "INTERFACE_LIBRARY")
    add_dependencies(fl_plugin ${target})
  endif()
endforeach()
set(files ${${name}_bundled_libraries})
if(TARGET ${name}_plugin)
  list(PREPEND files "$<TARGET_FILE:${name}_plugin>")
endif()
file(GENERATE OUTPUT "${CMAKE_BINARY_DIR}/plugin.files"
  CONTENT "$<JOIN:${files},\n>\n")
