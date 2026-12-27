CFLAGS ?= -O2 -g -Wall
CPPFLAGS := -Iinclude -DGREETING='"hello from corefarm"'
OBJ := build/main.o build/math.o build/strutil.o build/shape.o

all: build/app

build/app: $(OBJ)
	$(CXX) $(OBJ) -o $@

build/%.o: src/%.c | build
	$(CC) $(CPPFLAGS) $(CFLAGS) -MMD -MP -c $< -o $@

build/%.o: src/%.cpp | build
	$(CXX) $(CPPFLAGS) $(CFLAGS) -std=c++17 -MMD -MP -c $< -o $@

build:
	mkdir -p build

clean:
	rm -rf build

.PHONY: all clean
-include $(OBJ:.o=.d)
