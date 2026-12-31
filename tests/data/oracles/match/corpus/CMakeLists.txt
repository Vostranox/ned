# CMakeLists.txt -- language-layer probe
cmake_minimum_required(VERSION 3.20)
project(probe LANGUAGES C CXX)

set(SOURCES
  src/main.c
  src/util.c
)

if(WIN32)
  add_definitions(-DWIN32)
elseif(APPLE)
  message(STATUS "apple")
else()
  message(STATUS "other")
endif()

function(add_probe name)
  add_executable(${name} ${SOURCES})
  target_link_libraries(${name}
    PRIVATE m)
endfunction()

foreach(x IN ITEMS a b c)
  add_probe(probe_${x})
endforeach()
