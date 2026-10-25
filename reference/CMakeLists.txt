# SPDX-License-Identifier: AGPL-3.0-or-later
# 把上游 dsp/（AGPLv3，见 dsp-cpp/ 与 ATTRIBUTION.md）编成离线参考实现 dfx-ref。
# 只在 xtask parity 里被调用，不参与产品构建。
cmake_minimum_required(VERSION 3.16)
project(dfx_ref LANGUAGES C CXX)

set(CMAKE_CXX_STANDARD 14)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_CXX_EXTENSIONS OFF)
set(CMAKE_C_STANDARD 99)

file(STRINGS "${CMAKE_CURRENT_SOURCE_DIR}/build/srcs.txt" DFX_SOURCES)
# 这两个文件只被 COM/24-bit 转换路径用到，编进来省得再写桩。
list(APPEND DFX_SOURCES ptutil/PWAV/PwavConvert.cpp)
list(TRANSFORM DFX_SOURCES PREPEND "${CMAKE_CURRENT_SOURCE_DIR}/dsp-cpp/")
list(LENGTH DFX_SOURCES DFX_SOURCE_COUNT)
message(STATUS "dfx sources: ${DFX_SOURCE_COUNT}")

# Windows 大小写不敏感的 include 在 Linux 上要建别名。
execute_process(
  COMMAND python3 "${CMAKE_CURRENT_SOURCE_DIR}/gen_casefix.py"
  RESULT_VARIABLE CASEFIX_RESULT
  OUTPUT_VARIABLE CASEFIX_OUTPUT)
if(NOT CASEFIX_RESULT EQUAL 0)
  message(FATAL_ERROR "gen_casefix.py 失败: ${CASEFIX_OUTPUT}")
endif()
message(STATUS "${CASEFIX_OUTPUT}")

# 上游所有源码目录都在 include 路径上（原工程靠 MSVC 的相对包含）。
file(GLOB_RECURSE DFX_INCLUDE_DIRS LIST_DIRECTORIES true
  "${CMAKE_CURRENT_SOURCE_DIR}/dsp-cpp/ptechDsp/*"
  "${CMAKE_CURRENT_SOURCE_DIR}/dsp-cpp/ptutil/*")
set(DFX_DIRS "")
foreach(entry ${DFX_INCLUDE_DIRS})
  if(IS_DIRECTORY "${entry}")
    list(APPEND DFX_DIRS "${entry}")
  endif()
endforeach()

file(GLOB_RECURSE PTECH_SOURCES "${CMAKE_CURRENT_SOURCE_DIR}/ptech-lib/*.cpp")
# 鼠标/声音探测与离线 DSP 无关，不编。
list(FILTER PTECH_SOURCES EXCLUDE REGEX "operatingSystem(Mouse|Sounds)?\\.cpp$")

set(WINCOMPAT_SOURCES compat/wincompat.c compat/wincompat_reg.c)

add_library(dfx_static STATIC ${WINCOMPAT_SOURCES} ${DFX_SOURCES} ${PTECH_SOURCES})
target_include_directories(dfx_static PRIVATE
  "${CMAKE_CURRENT_SOURCE_DIR}/compat"
  "${CMAKE_CURRENT_SOURCE_DIR}/build/casefix"
  "${CMAKE_CURRENT_SOURCE_DIR}/dsp-cpp"
  "${CMAKE_CURRENT_SOURCE_DIR}/dsp-cpp/include"
  "${CMAKE_CURRENT_SOURCE_DIR}/dsp-cpp/ptutil/include"
  "${CMAKE_CURRENT_SOURCE_DIR}/dsp-cpp/ptComSftDfx"
  "${CMAKE_CURRENT_SOURCE_DIR}/ptech-lib"
  "${CMAKE_CURRENT_SOURCE_DIR}/ptech-lib/include"
  ${DFX_DIRS})
target_compile_definitions(dfx_static PRIVATE
  DSPSOFT_TARGET
  PT_DSP_BUILD=PT_DSP_DFX
  PT_NON_MFC
  WIN32)
# 上游是 MSVC 时代的代码：容忍它的松散写法，但错误仍然要拦。
target_compile_options(dfx_static PRIVATE -fpermissive -w -include "${CMAKE_CURRENT_SOURCE_DIR}/compat/dsp_int32.h")

add_executable(dfx-ref harness/main.cpp harness/ptech_stub.cpp)
target_link_libraries(dfx-ref PRIVATE dfx_static)
target_include_directories(dfx-ref PRIVATE
  "${CMAKE_CURRENT_SOURCE_DIR}/compat"
  "${CMAKE_CURRENT_SOURCE_DIR}/dsp-cpp/include"
  "${CMAKE_CURRENT_SOURCE_DIR}/dsp-cpp/ptutil/include"
  "${CMAKE_CURRENT_SOURCE_DIR}/ptech-lib/include")

install(TARGETS dfx-ref RUNTIME DESTINATION bin)
